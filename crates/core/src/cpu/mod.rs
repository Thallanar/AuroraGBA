//! CPU ARM7TDMI.
//!
//! Pipeline de 3 estágios: Fetch → Decode → Execute. Emulamos o efeito
//! visível: ao executar uma instrução ARM, PC já está adiantado em 8 bytes
//! (duas instruções de 4 bytes pré-buscadas). Em THUMB, adiantado em 4.

pub mod alu;
pub mod arm;
pub mod bios;
pub mod condition;
pub mod psr;
pub mod registers;
pub mod thumb;

use crate::bus::Bus;
use psr::{Cpsr, PsrFlags};
use registers::RegisterFile;

pub use psr::CpuMode;

#[cfg_attr(feature = "save-states", derive(serde::Serialize, serde::Deserialize))]
pub struct Cpu {
    pub regs: RegisterFile,
    pub cpsr: Cpsr,
    /// SPSR bancado por modo (5 slots: FIQ, IRQ, SVC, ABT, UND).
    pub spsr: [Cpsr; 5],
    /// Sinaliza ao step() que uma instrução causou branch e PC já está no destino.
    pub(crate) branched: bool,
    /// CPU em estado de Halt (SWI Halt/IntrWait): dorme até IE & IF != 0.
    pub halted: bool,
    /// Contadores de telemetria — úteis para smoke testing.
    pub stats: CpuStats,
    /// Cache de decode por endereço de ROM (ver [DecodeCache]). Fora do save
    /// state (é derivado da ROM); reconstruído sob demanda após um load.
    #[cfg_attr(feature = "save-states", serde(skip))]
    pub(crate) cache: DecodeCache,
    /// Ciclos internos (I) da instrução corrente: multiplicação, shift por
    /// registrador, o ciclo extra dos loads. Zerado a cada instrução.
    #[cfg_attr(feature = "save-states", serde(skip))]
    pub(crate) internal: u32,
    /// Endereço do SWI IntrWait/VBlankIntrWait em espera (ver `bios::intr_wait`).
    /// Fora do save state: ao carregar, o PC está no SWI e a espera recomeça.
    #[cfg_attr(feature = "save-states", serde(skip))]
    pub(crate) intr_wait_pc: Option<u32>,
}

/// Ciclos internos de uma multiplicação pelo valor do multiplicador (ARM7TDMI):
/// 1 se os 24 bits de cima são todos 0 ou todos 1, 2 com 16, 3 com 8, senão 4.
#[inline]
pub(crate) fn mul_cycles(v: u32) -> u32 {
    let top = |bits: u32| {
        let t = v >> bits;
        t == 0 || t == u32::MAX >> bits
    };
    if top(8) {
        1
    } else if top(16) {
        2
    } else if top(24) {
        3
    } else {
        4
    }
}

/// Handler de execução pré-resolvido (decode até a folha). Mesmo tipo para ARM
/// e THUMB — a instrução THUMB ocupa os 16 bits baixos do `u32`.
pub(crate) type Handler = fn(&mut Cpu, &mut Bus, u32);

/// Entradas por página do cache de decode (páginas alocadas sob demanda).
const PAGE_SLOTS: usize = 1024;

#[derive(Clone, Copy)]
struct DecodeSlot {
    /// Instrução crua (o fetch da ROM, feito uma única vez).
    raw: u32,
    /// Handler-folha resolvido; `None` = slot ainda não decodificado.
    handler: Option<Handler>,
}

const EMPTY_SLOT: DecodeSlot = DecodeSlot {
    raw: 0,
    handler: None,
};

/// Cache de decode do interpretador (Fase 10, etapa 1): pra código executando
/// da ROM (0x08–0x0D), o par `(instrução crua, handler-folha)` de cada endereço
/// é resolvido **uma vez** e reaproveitado — a ROM é imutável, então não há
/// invalidação. Código em RAM (BIOS/IWRAM/EWRAM) segue o fetch+decode normal.
/// O resultado é idêntico bit a bit: o handler recebe a mesma instrução crua
/// que o caminho sem cache leria do bus.
#[derive(Default)]
pub(crate) struct DecodeCache {
    /// Páginas ARM (slot = offset/4); `None` até a primeira execução na página.
    arm: Vec<Option<Box<[DecodeSlot]>>>,
    /// Páginas THUMB (slot = offset/2).
    thumb: Vec<Option<Box<[DecodeSlot]>>>,
}

impl DecodeCache {
    /// Dimensiona as tabelas de páginas pra uma ROM de `rom_len` bytes (chamado
    /// no `load_rom`). As páginas em si só alocam quando executadas.
    pub(crate) fn sized(rom_len: usize) -> Self {
        let pages = |slots: usize| slots.div_ceil(PAGE_SLOTS);
        DecodeCache {
            arm: vec![None; pages(rom_len / 4)],
            thumb: vec![None; pages(rom_len / 2)],
        }
    }
}

/// Offset dentro da ROM se o PC aponta pros espelhos do cartucho (0x08–0x0D).
#[inline]
fn rom_offset(pc: u32) -> Option<usize> {
    if (0x08..=0x0D).contains(&(pc >> 24)) {
        Some((pc & 0x01FF_FFFF) as usize)
    } else {
        None
    }
}

#[derive(Default)]
#[cfg_attr(feature = "save-states", derive(serde::Serialize, serde::Deserialize))]
pub struct CpuStats {
    pub arm_executed: u64,
    pub thumb_executed: u64,
    pub arm_unimplemented: u64,
    pub thumb_unimplemented: u64,
    /// Últimos N opcodes não implementados (pc, instr, is_thumb).
    pub recent_unimplemented: Vec<(u32, u32, bool)>,
}

impl CpuStats {
    pub fn record_unimpl(&mut self, pc: u32, instr: u32, thumb: bool) {
        if thumb {
            self.thumb_unimplemented += 1;
        } else {
            self.arm_unimplemented += 1;
        }
        if self.recent_unimplemented.len() < 32 {
            self.recent_unimplemented.push((pc, instr, thumb));
        }
    }
}

impl Cpu {
    pub fn new() -> Self {
        let mut cpu = Self {
            regs: RegisterFile::new(),
            cpsr: Cpsr::new(),
            spsr: [Cpsr::new(); 5],
            branched: false,
            halted: false,
            stats: CpuStats::default(),
            cache: DecodeCache::default(),
            internal: 0,
            intr_wait_pc: None,
        };
        // Reset state: Supervisor mode, IRQ/FIQ off, ARM, PC=0 (vetor reset).
        cpu.cpsr = Cpsr(CpuMode::Supervisor as u32 | PsrFlags::I.bits() | PsrFlags::F.bits());
        cpu.regs.switch_mode(CpuMode::Supervisor);
        cpu.regs.set_pc(0);
        cpu
    }

    /// Executa uma instrução e devolve os ciclos que ela custou: fetch do
    /// código (com o prefetch do cartucho), acessos de dados pelas esperas de
    /// cada região, ciclos internos e o recarregamento do pipeline num desvio.
    pub fn step(&mut self, bus: &mut Bus) -> u32 {
        // Halt (SWI Halt/IntrWait): dorme queimando ciclos até IE & IF != 0,
        // independentemente do IME. O timer/PPU continuam avançando no `Gba::step`.
        if self.halted {
            if bus.io.halt_condition_met() {
                self.halted = false;
            } else {
                return 1;
            }
        }

        // Atende IRQ pendente ANTES de executar (se permitido pelo CPSR).
        if bus.io.irq_pending() && !self.cpsr.irq_disabled() {
            self.enter_irq();
            return 1 + bus.timing.refill(0x0000_0018, 2);
        }

        if self.cpsr.thumb() {
            self.step_thumb(bus)
        } else {
            self.step_arm(bus)
        }
    }

    /// Entrada na exceção IRQ.
    /// Salva CPSR em SPSR_irq, PC = 0x18 (trampolim da BIOS), modo IRQ.
    ///
    /// `LR_irq = PC + 4`: no momento do check, `pc()` aponta para a próxima
    /// instrução (N). O trampolim retorna com `SUBS PC, LR, #4` → N, tanto em
    /// ARM quanto em THUMB (o bit T é restaurado do SPSR).
    fn enter_irq(&mut self) {
        let return_addr = self.regs.pc().wrapping_add(4);
        let old_cpsr = self.cpsr;
        self.cpsr.set_mode(CpuMode::Irq);
        self.cpsr.set_flag(PsrFlags::T, false);
        self.cpsr.set_flag(PsrFlags::I, true);
        self.regs.switch_mode(CpuMode::Irq);
        if let Some(idx) = CpuMode::Irq.spsr_index() {
            self.spsr[idx] = old_cpsr;
        }
        self.regs.set_lr(return_addr);
        // NÃO usar set_pc_arm aqui: ele marca `branched=true`, mas enter_irq roda
        // FORA de um passo de instrução. Se `branched` ficasse true, o próximo
        // step_arm (executando 0x18) pularia o recuo de PC e PERDERIA a instrução
        // em 0x1C (o `mov r0, #0x04000000` do trampolim) → ldr pc lê de r0 errado
        // → pula pra null → descarrilha. Setar o PC direto preserva o pipeline.
        self.regs.set_pc(0x0000_0018);
        self.branched = false;
    }

    fn step_arm(&mut self, bus: &mut Bus) -> u32 {
        let exec_pc = self.regs.pc();
        let (instr, handler) = self.fetch_decode_arm(exec_pc, bus);
        self.stats.arm_executed += 1;
        let fetch = bus.timing.fetch(exec_pc, 2);
        bus.timing.begin();
        self.internal = 0;

        // Pré-adianta PC em +8 ANTES de execute, simulando o pipeline:
        // quando a instrução ler PC, vê exec_pc + 8.
        self.regs.set_pc(exec_pc.wrapping_add(8));
        arm::execute_decoded(self, bus, instr, handler);

        // Se não houve branch, queremos terminar com PC = exec_pc + 4.
        let branched = self.branched;
        if !branched {
            self.regs.set_pc(exec_pc.wrapping_add(4));
        }
        self.branched = false;
        self.finish_cycles(bus, fetch, branched)
    }

    /// Fecha a conta da instrução: fetch + dados + internos (+ pipeline se
    /// desviou). Os ciclos fora do cartucho alimentam o prefetch.
    #[inline]
    fn finish_cycles(&mut self, bus: &mut Bus, fetch: u32, branched: bool) -> u32 {
        let internal = self.internal + bus.timing.did_read as u32;
        bus.timing.prefetch_idle(internal);
        let mut cycles = fetch + bus.timing.data + internal;
        if branched {
            let halfwords = if self.cpsr.thumb() { 1 } else { 2 };
            cycles += bus.timing.refill(self.regs.pc(), halfwords);
        }
        cycles
    }

    fn step_thumb(&mut self, bus: &mut Bus) -> u32 {
        let exec_pc = self.regs.pc();
        let (instr, handler) = self.fetch_decode_thumb(exec_pc, bus);
        self.stats.thumb_executed += 1;
        let fetch = bus.timing.fetch(exec_pc, 1);
        bus.timing.begin();
        self.internal = 0;
        self.regs.set_pc(exec_pc.wrapping_add(4));
        handler(self, bus, instr);
        let branched = self.branched;
        if !branched {
            self.regs.set_pc(exec_pc.wrapping_add(2));
        }
        self.branched = false;
        self.finish_cycles(bus, fetch, branched)
    }

    /// Fetch+decode ARM, pelo cache quando o PC está na ROM. O fetch de RAM
    /// (caminho raro) decodifica na hora, idêntico ao comportamento antigo.
    #[inline]
    fn fetch_decode_arm(&mut self, pc: u32, bus: &mut Bus) -> (u32, Handler) {
        if let Some(off) = rom_offset(pc) {
            let slot = off >> 2;
            let page = slot / PAGE_SLOTS;
            if page < self.cache.arm.len() {
                let entries = self.cache.arm[page]
                    .get_or_insert_with(|| vec![EMPTY_SLOT; PAGE_SLOTS].into_boxed_slice());
                let entry = &mut entries[slot % PAGE_SLOTS];
                if let Some(h) = entry.handler {
                    return (entry.raw, h);
                }
                let raw = bus.read_u32(pc);
                let h = arm::decode(raw);
                *entry = DecodeSlot {
                    raw,
                    handler: Some(h),
                };
                return (raw, h);
            }
        }
        let raw = bus.read_u32(pc);
        (raw, arm::decode(raw))
    }

    /// Fetch+decode THUMB, pelo cache quando o PC está na ROM.
    #[inline]
    fn fetch_decode_thumb(&mut self, pc: u32, bus: &mut Bus) -> (u32, Handler) {
        if let Some(off) = rom_offset(pc) {
            let slot = off >> 1;
            let page = slot / PAGE_SLOTS;
            if page < self.cache.thumb.len() {
                let entries = self.cache.thumb[page]
                    .get_or_insert_with(|| vec![EMPTY_SLOT; PAGE_SLOTS].into_boxed_slice());
                let entry = &mut entries[slot % PAGE_SLOTS];
                if let Some(h) = entry.handler {
                    return (entry.raw, h);
                }
                let raw = bus.read_u16(pc);
                let h = thumb::decode(raw);
                *entry = DecodeSlot {
                    raw: raw as u32,
                    handler: Some(h),
                };
                return (raw as u32, h);
            }
        }
        let raw = bus.read_u16(pc);
        (raw as u32, thumb::decode(raw))
    }

    /// Branch ARM: alinha em 4 e marca branch para o step pular o "recuo".
    pub(crate) fn set_pc_arm(&mut self, target: u32) {
        self.regs.set_pc(target & !0x3);
        self.branched = true;
    }

    /// Retorna o SPSR do modo atual (None em User/System).
    pub(crate) fn current_spsr(&self) -> Option<psr::Cpsr> {
        self.cpsr.mode().spsr_index().map(|i| self.spsr[i])
    }

    #[allow(dead_code)]
    pub(crate) fn set_pc_thumb(&mut self, target: u32) {
        self.regs.set_pc(target & !0x1);
        self.branched = true;
    }
}

impl Default for Cpu {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_gba_with_rom(rom_words: &[u32]) -> (Cpu, Bus) {
        let mut bus = Bus::new();
        // Coloca o código na EWRAM (0x02000000) para evitar dependência da ROM.
        for (i, w) in rom_words.iter().enumerate() {
            bus.write_u32(0x0200_0000 + (i as u32) * 4, *w);
        }
        let mut cpu = Cpu::new();
        cpu.regs.set_pc(0x0200_0000);
        (cpu, bus)
    }

    #[test]
    fn branch_forward_unconditional() {
        // B +8 (3 instruções à frente)  → encoding: EA 00 00 00 com offset 0
        // offset_24 = 0 → destino = PC(que vale exec_pc+8) + 0 = exec_pc+8
        // Cond=AL (0xE), bits 27..25 = 101, bit 24 = 0
        let b = 0xEA_00_00_00;
        let (mut cpu, mut bus) = make_gba_with_rom(&[b]);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.pc(), 0x0200_0008, "PC deve apontar para exec_pc+8");
    }

    #[test]
    fn branch_link_saves_lr() {
        // BL +0 (link). Cond=AL, bit 24 = 1.
        let bl = 0xEB_00_00_00;
        let (mut cpu, mut bus) = make_gba_with_rom(&[bl]);
        cpu.step(&mut bus);
        // LR deve guardar endereço da próxima instrução (exec_pc + 4).
        assert_eq!(cpu.regs.lr(), 0x0200_0004);
    }

    // ──────── Data Processing ────────

    /// MOV Rd, #imm (S=0). opcode=0xD, I=1.
    /// Cond=AL(0xE), bits 27..26=00, bit 25=1, opcode=1101, S=0, Rn=0(ignorado), Rd=0, imm=8.
    /// Encoding: 0xE3A0_0008  (MOV r0, #8)
    #[test]
    fn mov_immediate() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE3A0_0008]);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(0), 8);
    }

    /// ADD r1, r0, #5  →  0xE280_1005
    #[test]
    fn add_immediate() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE280_1005]);
        cpu.regs.set(0, 10);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(1), 15);
    }

    /// SUBS r0, r0, #1  com r0=0 → resultado 0xFFFFFFFF, N=1, Z=0, C=0 (borrow), V=0.
    /// Encoding: 0xE250_0001
    #[test]
    fn subs_sets_flags_negative_and_borrow() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE250_0001]);
        cpu.regs.set(0, 0);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(0), 0xFFFF_FFFF);
        assert!(cpu.cpsr.n());
        assert!(!cpu.cpsr.z());
        assert!(!cpu.cpsr.c()); // borrow → C=0 na convenção ARM
    }

    /// CMP r0, #5 com r0=5 → Z=1, N=0, C=1 (sem borrow).
    /// CMP = opcode 0xA, S=1, sem write. Encoding: 0xE350_0005.
    #[test]
    fn cmp_equal_sets_zero() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE350_0005]);
        cpu.regs.set(0, 5);
        cpu.step(&mut bus);
        assert!(cpu.cpsr.z());
        assert!(!cpu.cpsr.n());
        assert!(cpu.cpsr.c());
        assert_eq!(cpu.regs.get(0), 5, "CMP não deve escrever em Rd");
    }

    /// MOVS r0, r1, LSL #1 — testa barrel shifter com flag C.
    /// I=0, opcode=MOV(0xD), S=1, Rd=0, Rm=1, shift LSL #1.
    /// Encoding: 0xE1B0_0081
    #[test]
    fn movs_lsl_sets_carry() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE1B0_0081]);
        cpu.regs.set(1, 0x8000_0000);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(0), 0);
        assert!(cpu.cpsr.z());
        assert!(cpu.cpsr.c(), "LSL #1 sobre bit 31 deve setar C");
    }

    /// ORR r0, r0, #0xFF — testa lógica + sem alteração de C.
    /// Encoding: 0xE380_00FF
    #[test]
    fn orr_immediate() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE380_00FF]);
        cpu.regs.set(0, 0xFF00);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(0), 0xFFFF);
    }

    /// MRS r0, CPSR — copia CPSR para R0.
    /// Encoding: 0xE10F_0000
    #[test]
    fn mrs_reads_cpsr() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE10F_0000]);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(0), cpu.cpsr.0);
    }

    // ──────── Multiply ────────

    /// MUL r0, r1, r2  →  encoding: cond=E, 0000 00 00, Rd=0, Rn=0, Rs=2, 1001, Rm=1
    /// = 0xE000_0291
    #[test]
    fn mul_basic() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE000_0291]);
        cpu.regs.set(1, 7);
        cpu.regs.set(2, 6);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(0), 42);
    }

    /// MLA r0, r1, r2, r3 (r0 = r1*r2 + r3)
    /// Encoding: Cond=E, 000000 A=1 S=0, Rd=0, Rn=3, Rs=2, 1001, Rm=1 → 0xE020_3291
    #[test]
    fn mla_accumulates() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE020_3291]);
        cpu.regs.set(1, 5);
        cpu.regs.set(2, 6);
        cpu.regs.set(3, 7);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(0), 37);
    }

    /// UMULL r0, r1, r2, r3  → low=r0, high=r1, r2*r3 unsigned
    /// Encoding: cond=E, 0000 100 0 (U=0 unsigned, A=0, S=0), RdHi=1, RdLo=0, Rs=3, 1001, Rm=2
    /// = 0xE081_0392
    #[test]
    fn umull_basic() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE081_0392]);
        cpu.regs.set(2, 0xFFFF_FFFF);
        cpu.regs.set(3, 2);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(0), 0xFFFF_FFFE);
        assert_eq!(cpu.regs.get(1), 0x0000_0001);
    }

    // ──────── LDR / STR ────────

    /// STR r1, [r0, #4]; LDR r2, [r0, #4]  — escreve e lê de volta.
    /// STR: cond=E, 01 01 1000, Rn=0, Rd=1, off=4 → 0xE580_1004
    /// LDR: cond=E, 01 01 1001, Rn=0, Rd=2, off=4 → 0xE590_2004
    #[test]
    fn str_then_ldr_roundtrip() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE580_1004, 0xE590_2004]);
        cpu.regs.set(0, 0x0300_0000); // base aponta para IWRAM
        cpu.regs.set(1, 0xDEAD_BEEF);
        cpu.step(&mut bus);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(2), 0xDEAD_BEEF);
    }

    /// STRB / LDRB — escreve um byte e lê de volta.
    /// STRB r1, [r0]  → 0xE5C0_1000
    /// LDRB r2, [r0]  → 0xE5D0_2000
    #[test]
    fn strb_then_ldrb() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE5C0_1000, 0xE5D0_2000]);
        cpu.regs.set(0, 0x0300_0010);
        cpu.regs.set(1, 0xAB);
        cpu.step(&mut bus);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(2), 0xAB);
    }

    /// LDR com endereço desalinhado: addr=0x...01 → ROR de 8 bits.
    /// STR r1, [r0]; LDR r2, [r0, #1] (sem writeback)
    /// LDR: 0xE590_2001
    #[test]
    fn ldr_unaligned_rotates() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE580_1000, 0xE590_2001]);
        cpu.regs.set(0, 0x0300_0020);
        cpu.regs.set(1, 0x1234_5678);
        cpu.step(&mut bus);
        cpu.step(&mut bus);
        // Ler em offset 1: ROR(0x12345678, 8) = 0x78123456
        assert_eq!(cpu.regs.get(2), 0x7812_3456);
    }

    // ──────── Halfword Transfer ────────

    /// STRH r1, [r0]; LDRH r2, [r0]
    /// STRH: cond=E, 000 P=1 U=1 I=1 W=0 L=0, Rn=0, Rd=1, 0000_1011_0000 → 0xE1C0_10B0
    /// LDRH: cond=E, 000 P=1 U=1 I=1 W=0 L=1, Rn=0, Rd=2, 0000_1011_0000 → 0xE1D0_20B0
    #[test]
    fn strh_then_ldrh() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE1C0_10B0, 0xE1D0_20B0]);
        cpu.regs.set(0, 0x0300_0030);
        cpu.regs.set(1, 0xFFFF_BEEF);
        cpu.step(&mut bus);
        cpu.step(&mut bus);
        // LDRH só carrega 16 bits baixos, zero-extend.
        assert_eq!(cpu.regs.get(2), 0x0000_BEEF);
    }

    /// LDRSB r2, [r0] (signed byte). Byte 0xFF → 0xFFFFFFFF após sign-extend.
    /// STRB r1, [r0]; LDRSB r2, [r0]
    /// LDRSB encoding: cond=E, 000 P=1 U=1 I=1 W=0 L=1, Rn=0, Rd=2, 0000_1101_0000 → 0xE1D0_20D0
    #[test]
    fn ldrsb_sign_extends() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE5C0_1000, 0xE1D0_20D0]);
        cpu.regs.set(0, 0x0300_0040);
        cpu.regs.set(1, 0xFF);
        cpu.step(&mut bus); // STRB
        cpu.step(&mut bus); // LDRSB
        assert_eq!(cpu.regs.get(2), 0xFFFF_FFFF);
    }

    // ──────── Block Data Transfer (LDM/STM) ────────

    /// STMIA r0!, {r1, r2, r3}  e depois LDMIA r0!, {r4, r5, r6}.
    /// STM: cond=E, 100 P=0 U=1 S=0 W=1 L=0, Rn=0, list={r1,r2,r3}=0x000E → 0xE8A0_000E
    /// LDM: cond=E, 100 P=0 U=1 S=0 W=1 L=1, Rn=0, list={r4,r5,r6}=0x0070 → 0xE8B0_0070
    #[test]
    fn stmia_then_ldmia() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE8A0_000E, 0xE8B0_0070]);
        cpu.regs.set(0, 0x0300_0080);
        cpu.regs.set(1, 0x1111);
        cpu.regs.set(2, 0x2222);
        cpu.regs.set(3, 0x3333);
        cpu.step(&mut bus); // STM!
        assert_eq!(cpu.regs.get(0), 0x0300_008C); // 12 bytes adiantados
                                                  // Volta o base e recarrega em r4,r5,r6:
        cpu.regs.set(0, 0x0300_0080);
        cpu.step(&mut bus); // LDM!
        assert_eq!(cpu.regs.get(4), 0x1111);
        assert_eq!(cpu.regs.get(5), 0x2222);
        assert_eq!(cpu.regs.get(6), 0x3333);
        assert_eq!(cpu.regs.get(0), 0x0300_008C);
    }

    /// LDM com lista vazia (quirk ARMv4): transfere R15 e ajusta Rn em 0x40.
    /// LDMIA r0!, {} → 0xE8B0_0000
    #[test]
    fn ldm_empty_list_loads_pc_and_adds_0x40() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE8B0_0000]);
        cpu.regs.set(0, 0x0300_0000);
        bus.write_u32(0x0300_0000, 0x0800_1234); // destino do PC (alinhado em ARM)
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.pc(), 0x0800_1234, "R15 carregado do endereço base");
        assert_eq!(cpu.regs.get(0), 0x0300_0040, "Rn += 0x40");
    }

    /// Quirk STM: base na lista, mas não é o menor registrador → grava o valor
    /// já com writeback. STMDB r1!, {r0-r3} (STMFD) → 0xE921_000F.
    #[test]
    fn stm_base_in_list_not_lowest_stores_writeback() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE921_000F]);
        cpu.regs.set(0, 0xA);
        cpu.regs.set(1, 0x0300_0040); // base (também na lista, em r1)
        cpu.regs.set(2, 0xC);
        cpu.regs.set(3, 0xD);
        cpu.step(&mut bus);
        // STMFD com 4 regs: final = base - 0x10. r1 grava o valor final.
        let final_base = 0x0300_0040u32 - 0x10;
        assert_eq!(cpu.regs.get(1), final_base, "writeback de r1");
        // Memória: r0..r3 nas posições crescentes a partir de final_base.
        assert_eq!(bus.read_u32(final_base), 0xA, "r0 (menor) inalterado");
        assert_eq!(
            bus.read_u32(final_base + 4),
            final_base,
            "r1 grava o valor com writeback"
        );
        assert_eq!(bus.read_u32(final_base + 8), 0xC);
        assert_eq!(bus.read_u32(final_base + 12), 0xD);
    }

    // ──────── Single Data Swap ────────

    /// SWP r2, r1, [r0] — troca word: r2 = [r0]; [r0] = r1.
    /// Encoding: cond=E, 00010 B=0 00, Rn=0, Rd=2, 0000 1001, Rm=1 → 0xE1002091
    #[test]
    fn swp_word_exchanges() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE100_2091]);
        cpu.regs.set(0, 0x0300_0040); // endereço (IWRAM)
        cpu.regs.set(1, 0xCAFE_BABE); // valor a gravar
        bus.write_u32(0x0300_0040, 0x1234_5678); // valor antigo na memória
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(2), 0x1234_5678, "Rd recebe o valor antigo");
        assert_eq!(bus.read_u32(0x0300_0040), 0xCAFE_BABE, "memória recebe Rm");
    }

    /// SWPB r2, r1, [r0] — troca byte.
    /// Encoding: cond=E, 00010 B=1 00, Rn=0, Rd=2, 0000 1001, Rm=1 → 0xE1402091
    #[test]
    fn swpb_byte_exchanges() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE140_2091]);
        cpu.regs.set(0, 0x0300_0050);
        cpu.regs.set(1, 0xAB);
        bus.write_u8(0x0300_0050, 0xCD);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(2), 0xCD, "Rd recebe o byte antigo");
        assert_eq!(
            bus.read_u8(0x0300_0050),
            0xAB,
            "memória recebe o byte de Rm"
        );
    }

    /// SWP com Rd == Rm: troca registrador com memória de forma atômica.
    /// SWP r1, r1, [r0] → 0xE1001091
    #[test]
    fn swp_same_reg_swaps_with_memory() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE100_1091]);
        cpu.regs.set(0, 0x0300_0060);
        cpu.regs.set(1, 0x1111_2222);
        bus.write_u32(0x0300_0060, 0xAAAA_BBBB);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(1), 0xAAAA_BBBB);
        assert_eq!(bus.read_u32(0x0300_0060), 0x1111_2222);
    }

    // ──────── SWI ────────

    /// SWI #0 com BIOS oficial → entra em Supervisor, PC=0x08, LR_svc = exec_pc+4.
    /// Encoding: cond=E, 1111 0000 ... → 0xEF00_0000
    #[test]
    fn swi_enters_supervisor_mode() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xEF00_0000]);
        bus.hle_bios = false; // testa o caminho do vetor de exceção real
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.pc(), 0x08);
        assert_eq!(cpu.cpsr.mode(), CpuMode::Supervisor);
        assert_eq!(cpu.regs.lr(), 0x0200_0004);
    }

    /// SWI 0x06 (Div) com BIOS HLE: 10 / 3 → r0=3 (quociente), r1=1 (resto).
    /// O fluxo continua na próxima instrução (sem trocar modo/PC).
    /// Encoding ARM: 0xEF06_0000 (comment = 0x06 nos bits 23..16).
    #[test]
    fn hle_swi_div() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xEF06_0000]);
        cpu.regs.set(0, 10);
        cpu.regs.set(1, 3);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(0), 3, "quociente");
        assert_eq!(cpu.regs.get(1), 1, "resto");
        assert_eq!(cpu.regs.get(3), 3, "|quociente|");
        assert_eq!(cpu.regs.pc(), 0x0200_0004, "continua na próxima instrução");
        assert_eq!(cpu.cpsr.mode(), CpuMode::Supervisor, "não troca de modo");
    }

    /// SWI 0x02 (Halt) com HLE seguido de IRQ acorda a CPU e despacha.
    #[test]
    fn hle_swi_halt_then_wakes_on_irq() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xEF02_0000, 0xE320_F000]);
        cpu.step(&mut bus); // SWI Halt → cpu.halted = true
        assert!(cpu.halted);

        // Sem IRQ pendente: continua dormindo, PC não avança.
        let pc = cpu.regs.pc();
        cpu.step(&mut bus);
        assert!(cpu.halted);
        assert_eq!(cpu.regs.pc(), pc);

        // Levanta uma IRQ habilitada: acorda e (com IME+I ok) despacha ao vetor.
        bus.io.ie = 0x0001;
        bus.io.iflag = 0x0001;
        bus.io.ime = true;
        cpu.cpsr.set_flag(psr::PsrFlags::I, false);
        cpu.step(&mut bus); // sai do halt e entra em IRQ
        assert!(!cpu.halted);
        assert_eq!(cpu.regs.pc(), 0x18);
    }

    /// VBlankIntrWait só volta no VBlank: outra IRQ é atendida e a CPU torna a
    /// dormir. Acordar em qualquer uma estourava a fila do link no Ruby/Sapphire.
    fn check_vblank_intr_wait(mut cpu: Cpu, mut bus: Bus, size: u32) {
        const HANDLER: u32 = 0x0200_0100;
        let code = [
            0xE280_0C02u32, // add  r0, r0, #0x200  (r0 = 0x04000000 do trampolim)
            0xE1D0_10B2,    // ldrh r1, [r0, #2]    (IF)
            0xE1C0_10B2,    // strh r1, [r0, #2]    (reconhece)
            0xE59F_2004,    // ldr  r2, =0x03007FF8
            0xE1C2_10B0,    // strh r1, [r2]
            0xE12F_FF1E,    // bx   lr
            0x0300_7FF8,
        ];
        for (i, w) in code.iter().enumerate() {
            bus.write_u32(HANDLER + i as u32 * 4, *w);
        }
        bus.write_u32(0x0300_7FFC, HANDLER);
        let thumb = cpu.cpsr.thumb();
        cpu.setup_direct_boot();
        cpu.cpsr.set_flag(psr::PsrFlags::T, thumb);
        cpu.regs.set_pc(0x0200_0000);
        bus.io.ie = 0x0081; // VBlank + serial
        bus.write_u16(0x0300_7FF8, 1); // marca velha: tem que ser descartada

        let after = 0x0200_0000 + size;
        let mut run = |irq: u16| {
            bus.io.raise(irq);
            for _ in 0..60 {
                if cpu.regs.pc() == after {
                    return true;
                }
                cpu.step(&mut bus);
            }
            false
        };
        assert!(!run(0), "marca velha não conta");
        for _ in 0..3 {
            assert!(!run(0x0080), "IRQ serial não encerra a espera");
        }
        assert!(run(0x0001), "VBlank encerra a espera");
        assert_eq!(bus.read_u16(0x0300_7FF8) & 1, 0, "marca consumida");
    }

    #[test]
    fn vblank_intr_wait_ignora_outras_irqs_arm() {
        let (cpu, bus) = make_gba_with_rom(&[0xEF05_0000]);
        check_vblank_intr_wait(cpu, bus, 4);
    }

    #[test]
    fn vblank_intr_wait_ignora_outras_irqs_thumb() {
        let (cpu, bus) = make_gba_thumb(&[0xDF05]);
        check_vblank_intr_wait(cpu, bus, 2);
    }

    // ════════════════ THUMB ════════════════
    //
    // Para os testes THUMB, escrevemos as instruções como halfwords na EWRAM
    // e mudamos a CPU para estado THUMB.

    fn make_gba_thumb(words: &[u16]) -> (Cpu, Bus) {
        let mut bus = Bus::new();
        for (i, w) in words.iter().enumerate() {
            bus.write_u16(0x0200_0000 + (i as u32) * 2, *w);
        }
        let mut cpu = Cpu::new();
        cpu.cpsr.set_flag(psr::PsrFlags::T, true);
        cpu.regs.set_pc(0x0200_0000);
        (cpu, bus)
    }

    /// Fmt 3: MOV r0, #42  → 0010 0 000 00101010 = 0x202A
    #[test]
    fn thumb_mov_imm() {
        let (mut cpu, mut bus) = make_gba_thumb(&[0x202A]);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(0), 42);
    }

    /// Fmt 2: ADD r2, r0, r1 (op=ADD, I=0) → 0001100 001 000 010 = 0x1842
    #[test]
    fn thumb_add_reg() {
        let (mut cpu, mut bus) = make_gba_thumb(&[0x1842]);
        cpu.regs.set(0, 10);
        cpu.regs.set(1, 20);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(2), 30);
    }

    /// Fmt 1: LSL r1, r0, #4  → 00000 00100 000 001 = 0x0101
    #[test]
    fn thumb_lsl_imm() {
        let (mut cpu, mut bus) = make_gba_thumb(&[0x0101]);
        cpu.regs.set(0, 0xAB);
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.get(1), 0xAB0);
    }

    /// Fmt 5: BX r0 — pula para endereço em r0, com troca de estado pelo bit 0.
    /// op=BX(3), H1=0, H2=0, Rs=0, Rd=0 → 010001 11 0 0 000 000 = 0x4700
    #[test]
    fn thumb_bx_to_arm() {
        let (mut cpu, mut bus) = make_gba_thumb(&[0x4700]);
        cpu.regs.set(0, 0x0200_0100); // bit 0 = 0 → ARM
        cpu.step(&mut bus);
        assert!(!cpu.cpsr.thumb(), "Deve estar em ARM agora");
        assert_eq!(cpu.regs.pc(), 0x0200_0100);
    }

    /// Fmt 14: PUSH {r0, r1}; POP {r2, r3}
    /// PUSH {r0,r1}: 1011 010 0 00000011 = 0xB403
    /// POP  {r2,r3}: 1011 110 0 00001100 = 0xBC0C
    #[test]
    fn thumb_push_pop() {
        let (mut cpu, mut bus) = make_gba_thumb(&[0xB403, 0xBC0C]);
        cpu.regs.set(13, 0x0300_7F00); // SP
        cpu.regs.set(0, 0xAAAA);
        cpu.regs.set(1, 0xBBBB);
        cpu.step(&mut bus); // PUSH
        cpu.step(&mut bus); // POP
        assert_eq!(cpu.regs.get(2), 0xAAAA);
        assert_eq!(cpu.regs.get(3), 0xBBBB);
        assert_eq!(cpu.regs.get(13), 0x0300_7F00);
    }

    /// Fmt 18: B +4 (unconditional). offset_11 = 0x002 → +4 bytes (2 instr à frente).
    /// 11100 00000000010 = 0xE002
    #[test]
    fn thumb_unconditional_branch() {
        let (mut cpu, mut bus) = make_gba_thumb(&[0xE002]);
        cpu.step(&mut bus);
        // PC era 0x0200_0000, ficou +4 (do pipeline) +4 (offset) = 0x0200_0008
        assert_eq!(cpu.regs.pc(), 0x0200_0008);
    }

    // ──────── IRQ ────────

    /// Quando IE & IF != 0 e IME=1 e CPSR.I=0, a CPU entra em IRQ mode
    /// no próximo step (vetor 0x18).
    #[test]
    fn irq_dispatches_to_vector() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE320_F000]); // NOP (MSR cpsr_c, #0 — no-op safe)
                                                                    // Habilita IRQ globalmente e no CPSR.
        bus.io.ime = true;
        bus.io.ie = 0x0008; // TIMER0
        bus.io.iflag = 0x0008;
        cpu.cpsr.set_flag(psr::PsrFlags::I, false);

        cpu.step(&mut bus);
        assert_eq!(cpu.regs.pc(), 0x18);
        assert_eq!(cpu.cpsr.mode(), CpuMode::Irq);
        assert!(
            cpu.cpsr.irq_disabled(),
            "I bit deve ser setado ao entrar na exceção"
        );
    }

    /// Regressão (bug do boot do Emerald): após entrar no IRQ (PC=0x18), o
    /// trampolim da BIOS deve executar instrução-a-instrução SEM pular a de
    /// 0x1C. O bug era `enter_irq` chamar `set_pc_arm`, deixando `branched=true`;
    /// o step de 0x18 então pulava o recuo do PC e ia direto pra 0x20, perdendo
    /// o `mov r0, #0x04000000` de 0x1C → `ldr pc` lia r0 errado → pulo pra null.
    #[test]
    fn irq_trampoline_does_not_skip_instruction_after_vector() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE320_F000]);
        bus.io.ime = true;
        bus.io.ie = 0x0008;
        bus.io.iflag = 0x0008;
        cpu.cpsr.set_flag(psr::PsrFlags::I, false);

        cpu.step(&mut bus); // entra no IRQ
        assert_eq!(cpu.regs.pc(), 0x18);
        cpu.step(&mut bus); // executa 0x18 (stmfd) — não pode pular 0x1C
        assert_eq!(
            cpu.regs.pc(),
            0x1C,
            "o passo após o vetor de IRQ pulou a instrução em 0x1C"
        );
    }

    #[test]
    fn irq_blocked_when_cpsr_i_set() {
        let (mut cpu, mut bus) = make_gba_with_rom(&[0xE320_F000]);
        bus.io.ime = true;
        bus.io.ie = 0x0001;
        bus.io.iflag = 0x0001;
        cpu.cpsr.set_flag(psr::PsrFlags::I, true);
        cpu.step(&mut bus);
        assert_ne!(cpu.regs.pc(), 0x18, "IRQ não deve disparar com I=1");
    }

    #[test]
    fn branch_condition_false_skips() {
        // BEQ +8, mas Z=0 → não toma o branch, PC = exec_pc + 4.
        // Cond=EQ (0x0), bits 27..25 = 101.
        let beq = 0x0A_00_00_00;
        let (mut cpu, mut bus) = make_gba_with_rom(&[beq]);
        assert!(!cpu.cpsr.z());
        cpu.step(&mut bus);
        assert_eq!(cpu.regs.pc(), 0x0200_0004);
    }
}
