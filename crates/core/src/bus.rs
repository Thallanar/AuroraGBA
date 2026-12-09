//! Memory bus do GBA.
//!
//! Roteia reads/writes para a região correta usando os 4 bits superiores
//! do endereço (nibble de região), conforme GBATEK:
//!
//! | Nibble | Região              | Tamanho |
//! |--------|---------------------|---------|
//! | 0x0    | BIOS                | 16 KB   |
//! | 0x2    | EWRAM (on-board)    | 256 KB  |
//! | 0x3    | IWRAM (on-chip)     | 32 KB   |
//! | 0x4    | I/O Registers       | 1 KB    |
//! | 0x5    | Palette RAM         | 1 KB    |
//! | 0x6    | VRAM                | 96 KB   |
//! | 0x7    | OAM                 | 1 KB    |
//! | 0x8..D | Game Pak ROM (mirror) | até 32 MB |
//! | 0xE    | Game Pak SRAM       | 64 KB   |

use crate::cartridge::Cartridge;
use crate::dma::{self, Dma, Timing, DMA_BASE, DMA_END};
use crate::io::Io;

/// Registrador de esperas do cartucho (WAITCNT).
const WAITCNT: u32 = 0x0400_0204;
use crate::ppu::Ppu;

#[cfg_attr(feature = "save-states", derive(serde::Serialize, serde::Deserialize))]
pub struct Bus {
    // A BIOS é constante (HLE embutida) e não muda em runtime — fora do save
    // state; restaurada da instância viva no `load_state`.
    #[cfg_attr(feature = "save-states", serde(skip))]
    pub bios: Vec<u8>,
    /// Quando true, chamadas SWI são tratadas por HLE (BIOS embutida).
    /// Vira false se uma BIOS oficial for carregada no futuro.
    pub hle_bios: bool,
    #[cfg_attr(feature = "save-states", serde(with = "crate::boxed_bytes"))]
    pub ewram: Box<[u8; 0x40000]>, // 256 KB
    #[cfg_attr(feature = "save-states", serde(with = "crate::boxed_bytes"))]
    pub iwram: Box<[u8; 0x8000]>, // 32 KB
    pub io: Io,
    pub dma: Dma,
    pub ppu: Ppu,
    pub apu: crate::apu::Apu,
    #[cfg_attr(feature = "save-states", serde(with = "crate::boxed_bytes"))]
    pub palette: Box<[u8; 0x400]>, // 1 KB
    #[cfg_attr(feature = "save-states", serde(with = "crate::boxed_bytes"))]
    pub vram: Box<[u8; 0x18000]>, // 96 KB
    #[cfg_attr(feature = "save-states", serde(with = "crate::boxed_bytes"))]
    pub oam: Box<[u8; 0x400]>, // 1 KB
    pub cartridge: Cartridge,

    /// Ciclos decorridos mas ainda não entregues aos timers (batch por evento,
    /// espelha `Gba::ppu_pending`). Reconstruído na carga de save state (`skip`):
    /// zero força um flush imediato no próximo `step`, que recalcula a contagem.
    #[cfg_attr(feature = "save-states", serde(skip))]
    timer_pending: u32,
    /// Ciclos até o próximo overflow de timer. Quando ≤0, fazemos o flush
    /// (`flush_timers`) com `timer_pending` de uma vez. Ver
    /// [`Timers::cycles_until_event`](crate::timer::Timers::cycles_until_event).
    #[cfg_attr(feature = "save-states", serde(skip))]
    timer_countdown: i64,
    /// Algo pode ter feito uma FIFO do Direct Sound precisar de refill desde a
    /// última checagem: amostra consumida (overflow de timer), escrita em
    /// registrador de som/DMA, ou DMA rodado. O `Gba::step` só procura refill
    /// com isto ligado e o desliga quando a busca não acha nada — antes a busca
    /// rodava a cada instrução (~8-10% do frame). Na carga de save state volta
    /// ligado (checagem conservadora).
    #[cfg_attr(feature = "save-states", serde(skip, default = "yes"))]
    pub(crate) sound_dma_check: bool,

    /// Timing dos acessos da CPU (ver [`MemTiming`]). Fora do
    /// corpo do save state para não mudar o formato: o WAITCNT vai num trailer
    /// (ver `Gba::save_state`) e as tabelas são recalculadas na carga.
    #[cfg_attr(feature = "save-states", serde(skip))]
    pub(crate) timing: MemTiming,

    /// Ciclos de CPU ainda não entregues ao APU (batch, como os timers). O APU
    /// só é avançado quando alguém observa o estado dele: acesso a registrador
    /// de som, amostra consumida da FIFO (overflow de timer) e o fim de
    /// `run_frame`/`run_cycles`. Fora do save state: os `run_*` terminam com
    /// isto em zero.
    #[cfg_attr(feature = "save-states", serde(skip))]
    apu_pending: u32,
}

/// Custo, em ciclos, dos acessos à memória feitos pelas instruções (não pelo
/// DMA nem pelo frontend), por região (`addr >> 24`), conforme o GBATEK:
///
/// - 16/8 bits: `n16` (não-sequencial) / `s16` (sequencial);
/// - 32 bits: nas regiões de barramento de 16 bits (EWRAM, paleta, VRAM, ROM)
///   são dois acessos de 16 (N+S ou S+S); nas de 32 bits, um só.
///
/// A ROM tem esperas configuráveis pelo WAITCNT (0x04000204); a EWRAM fica fixa
/// em 2 esperas (o padrão do 0x04000800, que os jogos não mexem).
///
/// Também modela o **buffer de prefetch** do cartucho (WAITCNT bit 14): enquanto
/// a CPU gasta ciclos fora da ROM (dados em RAM, ciclos internos), o cartucho
/// adianta até 8 halfwords de código, e o fetch sequencial seguinte custa 1
/// ciclo em vez de `s16`. Um acesso de dados à ROM ou um desvio esvaziam o buffer.
#[derive(Clone)]
pub struct MemTiming {
    pub waitcnt: u16,
    n16: [u8; 16],
    s16: [u8; 16],
    n32: [u8; 16],
    s32: [u8; 16],
    prefetch: bool,
    /// Ciclos de dados acumulados na instrução corrente.
    pub(crate) data: u32,
    /// Endereço que tornaria o próximo acesso de dados sequencial.
    next_seq: u32,
    /// A instrução fez leitura de dados (LDR/LDM/POP… custam +1 ciclo interno).
    pub(crate) did_read: bool,
    /// Halfwords de código já no buffer de prefetch e progresso do próximo.
    pf_count: u32,
    pf_cycles: u32,
}

impl Default for MemTiming {
    fn default() -> Self {
        let mut t = Self {
            waitcnt: 0,
            n16: [1; 16],
            s16: [1; 16],
            n32: [1; 16],
            s32: [1; 16],
            prefetch: false,
            data: 0,
            next_seq: u32::MAX,
            did_read: false,
            pf_count: 0,
            pf_cycles: 0,
        };
        t.set_waitcnt(0);
        t
    }
}

impl MemTiming {
    /// Recalcula as tabelas a partir do WAITCNT.
    pub fn set_waitcnt(&mut self, w: u16) {
        const N: [u8; 4] = [4, 3, 2, 8];
        self.waitcnt = w;
        self.prefetch = w & (1 << 14) != 0;
        let mut n16 = [1u8; 16];
        let mut s16 = [1u8; 16];
        n16[0x2] = 3;
        s16[0x2] = 3;
        let ws = [
            (N[((w >> 2) & 3) as usize], [2, 1][((w >> 4) & 1) as usize]),
            (N[((w >> 5) & 3) as usize], [4, 1][((w >> 7) & 1) as usize]),
            (N[((w >> 8) & 3) as usize], [8, 1][((w >> 10) & 1) as usize]),
        ];
        for (i, (n, s)) in ws.iter().enumerate() {
            for r in [0x8 + 2 * i, 0x9 + 2 * i] {
                n16[r] = 1 + n;
                s16[r] = 1 + s;
            }
        }
        let sram = 1 + N[(w & 3) as usize];
        n16[0xE] = sram;
        s16[0xE] = sram;
        n16[0xF] = sram;
        s16[0xF] = sram;
        let mut n32 = n16;
        let mut s32 = s16;
        for r in [0x2, 0x5, 0x6, 0x8, 0x9, 0xA, 0xB, 0xC, 0xD] {
            n32[r] = n16[r] + s16[r];
            s32[r] = 2 * s16[r];
        }
        self.n16 = n16;
        self.s16 = s16;
        self.n32 = n32;
        self.s32 = s32;
    }

    #[inline]
    fn region(addr: u32) -> usize {
        ((addr >> 24) & 0xF) as usize
    }

    #[inline]
    fn is_rom(r: usize) -> bool {
        (0x8..=0xD).contains(&r)
    }

    /// Estado do buffer de prefetch (vai no trailer do save state, pra um
    /// estado carregado seguir ciclo a ciclo igual ao original).
    pub(crate) fn prefetch_state(&self) -> [u8; 2] {
        [self.pf_count as u8, self.pf_cycles as u8]
    }

    pub(crate) fn set_prefetch_state(&mut self, [count, cycles]: [u8; 2]) {
        self.pf_count = (count as u32).min(8);
        self.pf_cycles = cycles as u32;
    }

    /// Começo de uma instrução: zera o acumulado de dados.
    #[inline]
    pub(crate) fn begin(&mut self) {
        self.data = 0;
        self.next_seq = u32::MAX;
        self.did_read = false;
    }

    /// Cobra um acesso de dados de `width` bytes (1, 2 ou 4).
    #[inline]
    fn charge(&mut self, addr: u32, width: u32) {
        let r = Self::region(addr);
        let seq = addr == self.next_seq;
        self.next_seq = addr.wrapping_add(width);
        let c = match (width == 4, seq) {
            (false, false) => self.n16[r],
            (false, true) => self.s16[r],
            (true, false) => self.n32[r],
            (true, true) => self.s32[r],
        } as u32;
        self.data += c;
        if Self::is_rom(r) {
            // Dado na ROM: o cartucho para de adiantar código.
            self.pf_count = 0;
            self.pf_cycles = 0;
        } else {
            self.prefetch_idle(c);
        }
    }

    /// `cycles` em que a CPU não usou o cartucho: o prefetch adianta código.
    #[inline]
    pub(crate) fn prefetch_idle(&mut self, cycles: u32) {
        if !self.prefetch || self.pf_count >= 8 {
            return;
        }
        let step = self.s16[0x8] as u32;
        self.pf_cycles += cycles;
        while self.pf_cycles >= step && self.pf_count < 8 {
            self.pf_cycles -= step;
            self.pf_count += 1;
        }
    }

    /// Custo do fetch sequencial de código em `pc` (`halfwords` = 1 THUMB, 2 ARM).
    #[inline]
    pub(crate) fn fetch(&mut self, pc: u32, halfwords: u32) -> u32 {
        let r = Self::region(pc);
        if Self::is_rom(r) && self.prefetch {
            if self.pf_count >= halfwords {
                self.pf_count -= halfwords;
                return halfwords;
            }
            self.pf_count = 0;
            self.pf_cycles = 0;
        }
        if halfwords == 2 {
            self.s32[r] as u32
        } else {
            self.s16[r] as u32
        }
    }

    /// Desvio: o pipeline é recarregado com um fetch N + um S no destino, e o
    /// prefetch recomeça do zero.
    #[inline]
    pub(crate) fn refill(&mut self, pc: u32, halfwords: u32) -> u32 {
        let r = Self::region(pc);
        self.pf_count = 0;
        self.pf_cycles = 0;
        if halfwords == 2 {
            (self.n32[r] + self.s32[r]) as u32
        } else {
            (self.n16[r] + self.s16[r]) as u32
        }
    }
}

#[cfg(feature = "save-states")]
fn yes() -> bool {
    true
}

impl Bus {
    pub fn new() -> Self {
        Self {
            bios: crate::cpu::bios::builtin_bios(),
            hle_bios: true,
            ewram: Box::new([0; 0x40000]),
            iwram: Box::new([0; 0x8000]),
            io: Io::new(),
            dma: Dma::new(),
            ppu: Ppu::new(),
            apu: crate::apu::Apu::new(),
            palette: Box::new([0; 0x400]),
            vram: Box::new([0; 0x18000]),
            oam: Box::new([0; 0x400]),
            cartridge: Cartridge::default(),
            timer_pending: 0,
            timer_countdown: 0,
            sound_dma_check: true,
            timing: MemTiming::default(),
            apu_pending: 0,
        }
    }

    // ───────────────────────── Timers (batch) ─────────────────────────

    /// Endereços dos registradores de timer (TM0..TM3, counter + control).
    const TIMER_REGS: std::ops::RangeInclusive<u32> = 0x0400_0100..=0x0400_010F;

    /// Acumula `cycles` para o APU (ver `apu_pending`).
    #[inline]
    pub fn step_apu(&mut self, cycles: u32) {
        self.apu_pending += cycles;
    }

    /// Entrega ao APU os ciclos pendentes (gera as amostras até agora).
    #[inline]
    pub fn flush_apu(&mut self) {
        if self.apu_pending > 0 {
            let c = std::mem::take(&mut self.apu_pending);
            self.apu.tick(c);
        }
    }

    /// Avança o relógio dos timers por `cycles`, em batch: só toca de fato nos
    /// timers quando a contagem até o próximo overflow zera. Na imensa maioria
    /// das instruções isto é só dois inteiros — é daí que vem o ganho (antes
    /// `Timers::tick` rodava o laço de 4 unidades ~280k×/frame).
    #[inline]
    pub fn step_timers(&mut self, cycles: u32) {
        self.timer_pending += cycles;
        self.timer_countdown -= cycles as i64;
        if self.timer_countdown <= 0 {
            self.flush_timers();
        }
    }

    /// Processa os ciclos pendentes dos timers **agora** (catch-up): tica o
    /// acumulado, alimenta o Direct Sound nos overflows, levanta as IRQs de
    /// timer e recalcula a contagem. Chamado quando a contagem zera e antes de
    /// qualquer leitura/escrita de registrador de timer (pra dar o counter
    /// exato). Como a contagem para no 1º overflow, um flush processa no máximo
    /// um overflow por timer — sem agrupar amostras do Direct Sound, então o
    /// stream de áudio é o mesmo do tick por-instrução.
    fn flush_timers(&mut self) {
        let pending = std::mem::take(&mut self.timer_pending);
        if pending > 0 {
            let t = self.io.timers.tick(pending);
            if t.snd_overflows != [0, 0] {
                // O APU precisa estar em dia antes de a FIFO andar.
                self.flush_apu();
            }
            // Direct Sound: cada overflow dos timers 0/1 avança 1 amostra da FIFO.
            for (i, &count) in t.snd_overflows.iter().enumerate() {
                for _ in 0..count {
                    self.apu.on_timer_overflow(i as u8);
                    self.sound_dma_check = true;
                }
            }
            if t.irqs != 0 {
                self.io.raise(t.irqs);
            }
        }
        self.timer_countdown = self.io.timers.cycles_until_event() as i64;
    }

    // ─────────────── acessos da CPU (com custo em ciclos) ───────────────
    //
    // As instruções usam estes; DMA, BIOS HLE e frontends usam os `read_*`/
    // `write_*` crus, que não cobram (o acumulado é zerado a cada instrução).

    #[inline]
    pub(crate) fn cpu_read_u8(&mut self, addr: u32) -> u8 {
        self.timing.charge(addr, 1);
        self.timing.did_read = true;
        self.read_u8(addr)
    }
    #[inline]
    pub(crate) fn cpu_read_u16(&mut self, addr: u32) -> u16 {
        self.timing.charge(addr, 2);
        self.timing.did_read = true;
        self.read_u16(addr)
    }
    #[inline]
    pub(crate) fn cpu_read_u32(&mut self, addr: u32) -> u32 {
        self.timing.charge(addr, 4);
        self.timing.did_read = true;
        self.read_u32(addr)
    }
    #[inline]
    pub(crate) fn cpu_write_u8(&mut self, addr: u32, val: u8) {
        self.timing.charge(addr, 1);
        self.write_u8(addr, val)
    }
    #[inline]
    pub(crate) fn cpu_write_u16(&mut self, addr: u32, val: u16) {
        self.timing.charge(addr, 2);
        self.write_u16(addr, val)
    }
    #[inline]
    pub(crate) fn cpu_write_u32(&mut self, addr: u32, val: u32) {
        self.timing.charge(addr, 4);
        self.write_u32(addr, val)
    }

    // ───────────────────── reads ─────────────────────

    pub fn read_u8(&mut self, addr: u32) -> u8 {
        let region = (addr >> 24) & 0xF;
        match region {
            0x0 => self.bios.get(addr as usize).copied().unwrap_or(0),
            0x2 => self.ewram[(addr as usize) & 0x3FFFF],
            0x3 => self.iwram[(addr as usize) & 0x7FFF],
            0x4 => {
                // PPU regs: 0x04000000..0x04000056; DMA: 0xB0..0xDF; resto via Io.
                if (DMA_BASE..DMA_END).contains(&addr) {
                    self.dma.read_u8(addr)
                } else if addr < 0x0400_0060 {
                    self.ppu.read_u8(addr)
                } else if addr < 0x0400_00B0 {
                    self.flush_apu();
                    self.apu.read_u8(addr) // registradores de som (0x60-0xAF)
                } else {
                    // Ler um counter de timer exige o valor atual: faz catch-up
                    // dos ciclos pendentes antes (avança o counter sem overflow,
                    // pois ainda não chegamos ao próximo evento).
                    if Self::TIMER_REGS.contains(&addr) {
                        self.flush_timers();
                    }
                    match addr {
                        WAITCNT => self.timing.waitcnt as u8,
                        a if a == WAITCNT + 1 => (self.timing.waitcnt >> 8) as u8,
                        _ => self.io.read_u8(addr),
                    }
                }
            }
            0x5 => self.palette[(addr as usize) & 0x3FF],
            0x6 => self.vram[vram_offset(addr)],
            0x7 => self.oam[(addr as usize) & 0x3FF],
            0x8..=0xD => {
                let off = addr & 0x01FF_FFFF;
                // GPIO/RTC do cartucho (0x0C4..0x0C9): se em modo legível, devolve
                // o registrador; senão cai na ROM (open bus).
                if (crate::rtc::GPIO_DATA..=crate::rtc::GPIO_END).contains(&off) {
                    if let Some(v) = self.cartridge.gpio.read(off) {
                        return v;
                    }
                }
                self.cartridge.rom.get(off as usize).copied().unwrap_or(0)
            }
            0xE | 0xF => self.cartridge.read_save_u8(addr),
            _ => 0, // open bus (placeholder)
        }
    }

    // As regiões de memória "puras" (RAM/VRAM/OAM/ROM) leem os bytes contíguos
    // do slice numa só passada — uma checagem de região em vez de 2-4 idas ao
    // `read_u8`. As regiões com roteamento/efeito (BIOS, I/O, SRAM, EEPROM,
    // GPIO) caem no caminho por bytes, que preserva o comportamento exato.
    pub fn read_u16(&mut self, addr: u32) -> u16 {
        let a = addr & !1; // alinhamento half-word
        match (a >> 24) & 0xF {
            0x2 => {
                let o = (a as usize) & 0x3FFFF;
                u16::from_le_bytes([self.ewram[o], self.ewram[o + 1]])
            }
            0x3 => {
                let o = (a as usize) & 0x7FFF;
                u16::from_le_bytes([self.iwram[o], self.iwram[o + 1]])
            }
            0x5 => {
                let o = (a as usize) & 0x3FF;
                u16::from_le_bytes([self.palette[o], self.palette[o + 1]])
            }
            0x6 => {
                let o = vram_offset(a);
                u16::from_le_bytes([self.vram[o], self.vram[o + 1]])
            }
            0x7 => {
                let o = (a as usize) & 0x3FF;
                u16::from_le_bytes([self.oam[o], self.oam[o + 1]])
            }
            0x8..=0xD => self.read_rom_u16(a),
            _ => {
                let lo = self.read_u8(a) as u16;
                let hi = self.read_u8(a + 1) as u16;
                lo | (hi << 8)
            }
        }
    }

    pub fn read_u32(&mut self, addr: u32) -> u32 {
        let a = addr & !3; // alinhamento word
        match (a >> 24) & 0xF {
            0x2 => {
                let o = (a as usize) & 0x3FFFF;
                u32::from_le_bytes(self.ewram[o..o + 4].try_into().unwrap())
            }
            0x3 => {
                let o = (a as usize) & 0x7FFF;
                u32::from_le_bytes(self.iwram[o..o + 4].try_into().unwrap())
            }
            0x5 => {
                let o = (a as usize) & 0x3FF;
                u32::from_le_bytes(self.palette[o..o + 4].try_into().unwrap())
            }
            0x6 => {
                let o = vram_offset(a);
                u32::from_le_bytes(self.vram[o..o + 4].try_into().unwrap())
            }
            0x7 => {
                let o = (a as usize) & 0x3FF;
                u32::from_le_bytes(self.oam[o..o + 4].try_into().unwrap())
            }
            0x8..=0xD => {
                let lo = self.read_rom_u16(a) as u32;
                let hi = self.read_rom_u16(a + 2) as u32;
                lo | (hi << 16)
            }
            _ => {
                let b0 = self.read_u8(a) as u32;
                let b1 = self.read_u8(a + 1) as u32;
                let b2 = self.read_u8(a + 2) as u32;
                let b3 = self.read_u8(a + 3) as u32;
                b0 | (b1 << 8) | (b2 << 16) | (b3 << 24)
            }
        }
    }

    /// Lê um halfword da região de cartucho (ROM 0x8..0xD). Mantém o roteamento
    /// de GPIO/RTC (0x0C4..0x0C9, raro) e o caso da EEPROM; o corpo comum lê dois
    /// bytes contíguos da ROM (open bus = 0 fora dela).
    #[inline]
    fn read_rom_u16(&mut self, a: u32) -> u16 {
        // EEPROM (região 0x0D) responde 1 bit por halfword lido, via DMA.
        if (a >> 24) & 0xF == 0xD && self.cartridge.is_eeprom() {
            return self.cartridge.eeprom_read_bit() as u16;
        }
        let off = (a & 0x01FF_FFFF) as usize;
        // GPIO/RTC: caminho por bytes (roteamento especial).
        if (crate::rtc::GPIO_DATA..=crate::rtc::GPIO_END).contains(&(off as u32)) {
            let lo = self.read_u8(a) as u16;
            let hi = self.read_u8(a + 1) as u16;
            return lo | (hi << 8);
        }
        let rom = &self.cartridge.rom;
        let lo = rom.get(off).copied().unwrap_or(0) as u16;
        let hi = rom.get(off + 1).copied().unwrap_or(0) as u16;
        lo | (hi << 8)
    }

    // ───────────────────── writes ─────────────────────

    pub fn write_u8(&mut self, addr: u32, val: u8) {
        let region = (addr >> 24) & 0xF;
        match region {
            0x0 => { /* BIOS é read-only */ }
            0x2 => self.ewram[(addr as usize) & 0x3FFFF] = val,
            0x3 => self.iwram[(addr as usize) & 0x7FFF] = val,
            0x4 => {
                // Som (SOUNDCNT/FIFOs) e DMA: podem mudar a condição de refill.
                if (0x0400_0080..DMA_END).contains(&addr) {
                    self.sound_dma_check = true;
                }
                if (DMA_BASE..DMA_END).contains(&addr) {
                    // Habilitar um canal com timing imediato dispara a cópia já.
                    if let Some(n) = self.dma.write_u8(addr, val) {
                        if self.dma.channels[n].timing() == Timing::Immediate {
                            self.run_dma_channel(n);
                        }
                    }
                } else if addr < 0x0400_0060 {
                    self.ppu.write_u8(addr, val);
                } else if addr < 0x0400_00B0 {
                    self.flush_apu();
                    self.apu.write_u8(addr, val); // registradores de som (0x60-0xAF)
                } else if Self::TIMER_REGS.contains(&addr) {
                    // Catch-up sob a config ANTIGA, aplica a escrita, e ressincroniza
                    // a contagem (mudou reload/prescaler/enable → muda o evento).
                    self.flush_timers();
                    self.io.write_u8(addr, val);
                    self.timer_countdown = self.io.timers.cycles_until_event() as i64;
                } else if addr == WAITCNT || addr == WAITCNT + 1 {
                    let w = self.timing.waitcnt;
                    let w = if addr == WAITCNT {
                        (w & 0xFF00) | val as u16
                    } else {
                        (w & 0x00FF) | ((val as u16) << 8)
                    };
                    // Bit 15 (tipo do cartucho) é só leitura.
                    self.timing.set_waitcnt(w & 0x7FFF);
                } else {
                    self.io.write_u8(addr, val);
                }
            }
            // Quirk de STRB em memória de vídeo (GBATEK): escrever 1 byte em
            // Palette/VRAM-BG duplica o valor nos dois bytes do halfword; em
            // VRAM-OBJ e OAM o byte é simplesmente ignorado.
            0x5 => {
                let o = ((addr as usize) & 0x3FF) & !1;
                self.palette[o] = val;
                self.palette[o + 1] = val;
            }
            0x6 => {
                let off = vram_offset(addr) & !1;
                // Início da região de OBJ na VRAM: 0x14000 em modos bitmap,
                // 0x10000 em modos de tiles.
                let obj_start = if (self.ppu.dispcnt & 0b111) >= 3 {
                    0x14000
                } else {
                    0x10000
                };
                if off < obj_start {
                    self.vram[off] = val;
                    self.vram[off + 1] = val;
                }
            }
            0x7 => { /* byte writes em OAM são ignorados */ }
            0x8..=0xD => {
                // ROM é read-only, exceto os registradores de GPIO/RTC do cartucho.
                let off = addr & 0x01FF_FFFF;
                if (crate::rtc::GPIO_DATA..=crate::rtc::GPIO_END).contains(&off) {
                    self.cartridge.gpio.write(off, val);
                }
            }
            0xE | 0xF => self.cartridge.write_save_u8(addr, val),
            _ => {}
        }
    }

    pub fn write_u16(&mut self, addr: u32, val: u16) {
        let a = addr & !1;
        // EEPROM (região 0x0D): cada halfword escrito empurra 1 bit de comando.
        if (a >> 24) & 0xF == 0xD && self.cartridge.is_eeprom() {
            self.cartridge.eeprom_write_bit((val & 1) as u8);
            return;
        }
        // SIO: registradores de 16 bits com escrita ATÔMICA (STRH é o jeito
        // documentado de programá-los). Decompor em bytes dispararia a
        // transferência no SIOCNT com o byte de modo antigo. O teste de
        // região vem primeiro pra ficar fora do caminho quente (VRAM/RAM).
        if (a >> 24) & 0xF == 0x4 && sio_reg(a) {
            if self.io.sio.write_u16(a, val) {
                self.io.raise(crate::io::irq_bits::SERIAL);
            }
            return;
        }
        let [lo, hi] = val.to_le_bytes();
        // As regiões de vídeo são escritas diretamente: o quirk de duplicação
        // só vale para STRB (byte), não para STRH/STR (halfword/word).
        match (a >> 24) & 0xF {
            0x5 => {
                let o = (a as usize) & 0x3FF;
                self.palette[o] = lo;
                self.palette[o + 1] = hi;
            }
            0x6 => {
                let o = vram_offset(a);
                self.vram[o] = lo;
                self.vram[o + 1] = hi;
            }
            0x7 => {
                let o = (a as usize) & 0x3FF;
                self.oam[o] = lo;
                self.oam[o + 1] = hi;
            }
            _ => {
                self.write_u8(a, lo);
                self.write_u8(a + 1, hi);
            }
        }
    }

    pub fn write_u32(&mut self, addr: u32, val: u32) {
        let a = addr & !3;
        // SIO (ex.: STR no SIODATA32): dois halfwords atômicos.
        if (a >> 24) & 0xF == 0x4 && sio_reg(a) {
            self.write_u16(a, val as u16);
            self.write_u16(a + 2, (val >> 16) as u16);
            return;
        }
        match (a >> 24) & 0xF {
            // Vídeo: dois halfwords diretos (mantém o caminho sem quirk de byte).
            0x5..=0x7 => {
                self.write_u16(a, val as u16);
                self.write_u16(a + 2, (val >> 16) as u16);
            }
            _ => {
                self.write_u8(a, val as u8);
                self.write_u8(a + 1, (val >> 8) as u8);
                self.write_u8(a + 2, (val >> 16) as u8);
                self.write_u8(a + 3, (val >> 24) as u8);
            }
        }
    }

    // ───────────────────────── DMA ─────────────────────────

    /// Roda todos os canais habilitados cujo timing casa com o evento dado
    /// (chamado pelo `Gba::step` no início do VBlank/HBlank).
    pub fn run_dma_timing(&mut self, timing: Timing) {
        for n in 0..4 {
            if self.dma.channels[n].enabled() && self.dma.channels[n].timing() == timing {
                self.run_dma_channel(n);
            }
        }
    }

    /// Executa uma transferência completa do canal `n`. Atualiza os ponteiros
    /// internos, trata repeat/reload, limpa o enable quando termina e levanta
    /// a IRQ de fim de DMA se habilitada.
    fn run_dma_channel(&mut self, n: usize) {
        // Cópia local (DmaChannel é Copy): evita aliasing com self.read/write.
        let mut ch = self.dma.channels[n];
        if !ch.enabled() {
            return;
        }

        let unit = ch.unit_bytes();
        let src_step: i64 = match ch.src_control() {
            1 => -(unit as i64),
            2 => 0,
            _ => unit as i64, // 0=inc, 3=proibido (tratado como inc)
        };
        let dst_step: i64 = match ch.dst_control() {
            1 => -(unit as i64),
            2 => 0,
            _ => unit as i64, // 0=inc, 3=inc+reload
        };

        let mut src = ch.int_src;
        let mut dst = ch.int_dst;
        for _ in 0..ch.int_count {
            if unit == 4 {
                let v = self.read_u32(src);
                self.write_u32(dst, v);
            } else {
                let v = self.read_u16(src);
                self.write_u16(dst, v);
            }
            src = (src as i64 + src_step) as u32;
            dst = (dst as i64 + dst_step) as u32;
        }
        ch.int_src = src;
        ch.int_dst = dst;

        // Repeat (exceto imediato) recarrega; senão desabilita o canal.
        if ch.repeat() && ch.timing() != Timing::Immediate {
            dma::reload(&mut ch, n);
        } else {
            ch.control &= !(1 << 15);
        }

        let raise_irq = ch.irq_on_end();
        self.dma.channels[n] = ch;
        self.sound_dma_check = true;
        if raise_irq {
            self.io.raise(1 << (8 + n)); // DMA0..3 = bits 8..11
        }
    }
}

impl Default for Bus {
    fn default() -> Self {
        Self::new()
    }
}

/// VRAM tem 96 KB mas é espelhada em janelas de 128 KB com folding 64K+32K+32K.
/// O endereço (alinhado) é um registrador serial? (SIOMULTI/SIOCNT/SIOMLT_SEND
/// em 0x120-0x12A e RCNT em 0x134 — os 16-bit que exigem escrita atômica.)
fn sio_reg(a: u32) -> bool {
    (crate::sio::SIOMULTI0_ADDR..=crate::sio::SIOMLT_SEND_ADDR).contains(&a)
        || a == crate::sio::RCNT_ADDR
}

fn vram_offset(addr: u32) -> usize {
    let a = (addr as usize) & 0x1FFFF;
    if a < 0x10000 {
        a
    } else {
        0x10000 + (a & 0x7FFF)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waitcnt_define_as_esperas_da_rom() {
        let mut t = MemTiming::default();
        // WAITCNT = 0 (boot): WS0 N=4+1, S=2+1; palavra de ROM = N16 + S16.
        assert_eq!((t.n16[0x8], t.s16[0x8], t.n32[0x8]), (5, 3, 8));
        // 0x4317 (SDK da Nintendo): WS0 3/1, SRAM 8 esperas, prefetch ligado.
        t.set_waitcnt(0x4317);
        assert_eq!(
            (t.n16[0x8], t.s16[0x8], t.n32[0x8], t.s32[0x8]),
            (4, 2, 6, 4)
        );
        assert_eq!(t.n16[0xE], 9);
        assert!(t.prefetch);
        // IWRAM é 1 ciclo; EWRAM 3 por halfword e 6 por palavra.
        assert_eq!((t.n32[0x3], t.n16[0x2], t.n32[0x2]), (1, 3, 6));
    }

    #[test]
    fn acesso_sequencial_e_prefetch() {
        let mut t = MemTiming::default();
        t.set_waitcnt(0x4317);
        t.begin();
        // LDM de 3 palavras na EWRAM: N + S + S.
        t.charge(0x0200_0000, 4);
        t.charge(0x0200_0004, 4);
        t.charge(0x0200_0008, 4);
        assert_eq!(t.data, 6 + 6 + 6);
        // Esses 18 ciclos fora do cartucho encheram o buffer (8 halfwords):
        // os fetches THUMB sequenciais seguintes custam 1 ciclo.
        assert_eq!(t.fetch(0x0800_0100, 1), 1);
        // Sem prefetch, o fetch sequencial custa S16.
        let mut t = MemTiming::default();
        t.set_waitcnt(0x0317);
        t.prefetch_idle(100);
        assert_eq!(t.fetch(0x0800_0100, 1), 2);
        // Desvio pra ROM: N + S.
        assert_eq!(t.refill(0x0800_0000, 1), 6);
    }

    // Endereços dos registradores do canal 0 de DMA.
    const DMA0_SAD: u32 = 0x0400_00B0;
    const DMA0_DAD: u32 = 0x0400_00B4;
    const DMA0_CNT_L: u32 = 0x0400_00B8;
    const DMA0_CNT_H: u32 = 0x0400_00BA;

    const SRC: u32 = 0x0200_0000;
    const DST: u32 = 0x0200_1000;

    /// Configura e dispara um DMA imediato do canal 0 com o controle dado.
    fn setup_immediate_dma(bus: &mut Bus, count: u16, control: u16) {
        bus.write_u32(DMA0_SAD, SRC);
        bus.write_u32(DMA0_DAD, DST);
        bus.write_u16(DMA0_CNT_L, count);
        // Escrever o controle (com enable) dispara a transferência imediata.
        bus.write_u16(DMA0_CNT_H, control);
    }

    #[test]
    fn dma_immediate_word_copy() {
        let mut bus = Bus::new();
        for i in 0..4u32 {
            bus.write_u32(SRC + i * 4, 0x1100_0000 + i);
        }
        // enable | 32-bit | timing imediato | src inc | dst inc.
        setup_immediate_dma(&mut bus, 4, (1 << 15) | (1 << 10));
        for i in 0..4u32 {
            assert_eq!(bus.read_u32(DST + i * 4), 0x1100_0000 + i);
        }
        // Sem repeat: o enable deve estar limpo após terminar.
        assert!(!bus.dma.channels[0].enabled());
    }

    #[test]
    fn dma_immediate_halfword_copy() {
        let mut bus = Bus::new();
        for i in 0..6u32 {
            bus.write_u16(SRC + i * 2, 0xA000 + i as u16);
        }
        // enable | 16-bit (bit10=0).
        setup_immediate_dma(&mut bus, 6, 1 << 15);
        for i in 0..6u32 {
            assert_eq!(bus.read_u16(DST + i * 2), 0xA000 + i as u16);
        }
    }

    #[test]
    fn dma_fixed_source_fill() {
        let mut bus = Bus::new();
        bus.write_u32(SRC, 0xCAFE_F00D);
        // enable | 32-bit | src fixo (bits 7-8 = 2 → 0b10 << 7 = 0x100).
        setup_immediate_dma(&mut bus, 3, (1 << 15) | (1 << 10) | (2 << 7));
        for i in 0..3u32 {
            assert_eq!(bus.read_u32(DST + i * 4), 0xCAFE_F00D);
        }
    }

    #[test]
    fn strb_to_palette_duplicates_halfword() {
        let mut bus = Bus::new();
        // STRB 0xAB em 0x05000000 → halfword 0xABAB.
        bus.write_u8(0x0500_0000, 0xAB);
        assert_eq!(bus.read_u16(0x0500_0000), 0xABAB);
        // Endereço ímpar duplica no mesmo halfword.
        bus.write_u8(0x0500_0003, 0xCD);
        assert_eq!(bus.read_u16(0x0500_0002), 0xCDCD);
    }

    #[test]
    fn strb_to_oam_is_ignored() {
        let mut bus = Bus::new();
        bus.write_u16(0x0700_0000, 0x1234);
        bus.write_u8(0x0700_0000, 0xFF); // deve ser ignorado
        assert_eq!(bus.read_u16(0x0700_0000), 0x1234);
    }

    #[test]
    fn strh_to_palette_is_not_duplicated() {
        let mut bus = Bus::new();
        // STRH grava o valor real (sem o quirk de duplicação do byte).
        bus.write_u16(0x0500_0000, 0x1234);
        assert_eq!(bus.read_u16(0x0500_0000), 0x1234);
    }

    #[test]
    fn strb_to_obj_vram_is_ignored_in_tile_mode() {
        let mut bus = Bus::new();
        bus.ppu.dispcnt = 0; // modo 0 (tiles): OBJ começa em 0x10000
                             // 0x06010000 cai na região de OBJ → byte ignorado.
        bus.write_u8(0x0601_0000, 0xEE);
        assert_eq!(bus.vram[0x10000], 0x00);
        // Já em VRAM-BG (0x06000000) duplica normalmente.
        bus.write_u8(0x0600_0000, 0xEE);
        assert_eq!(bus.read_u16(0x0600_0000), 0xEEEE);
    }

    #[test]
    fn dma_irq_on_end_raises_flag() {
        let mut bus = Bus::new();
        bus.write_u32(SRC, 0);
        // enable | 32-bit | IRQ on end (bit14).
        setup_immediate_dma(&mut bus, 1, (1 << 15) | (1 << 10) | (1 << 14));
        // DMA0 → bit 8 do IF.
        assert!(bus.io.iflag & (1 << 8) != 0);
    }
}
