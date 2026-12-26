//! Módulo Shiny Hunter — automatiza a caça de Pokémon shiny.
//!
//! Suporte inicial: Gen 3 (Ruby/Sapphire/Emerald, FireRed/LeafGreen).
//!
//! Arquitetura (data-driven):
//!   - [`games::GameProfile`] descreve, em dados puros, onde cada jogo guarda os
//!     Pokémon na RAM. O emulador identifica o jogo pelo header e carrega o
//!     perfil ([`games::detect`]).
//!   - O [`Hunter`] dirige o loop genérico: reset → avança até o encontro → lê
//!     o PID do slot do alvo → checa a fórmula shiny → repete se não for.
//!
//! A shininess depende do **TID/SID do jogador** (constante do save), não do
//! Pokémon: por isso lemos o TID/SID do líder do time do jogador e o PID do
//! slot específico do alvo. Não fazemos varredura — endereçamos o slot exato,
//! então o time do jogador estar shiny nunca confunde a leitura do selvagem.

use auroragba_core::joypad::Button;
use auroragba_core::Gba;

pub mod games;
pub mod gfx;
pub mod help;
pub mod lang;
pub mod wild;

use games::{Approach, Daycare, GameProfile, HuntMethod, SaveAddr, TargetDef};

/// Força (em malha fechada) a seleção do inicial pro Poké Ball do alvo.
///
/// Em vez de "apertar direção" (que andava com o personagem no overworld e
/// confirmava o centro assim que a bag abria), escrevemos o byte da seleção
/// (`gTasks[i].data[0]`) direto — **mas só** quando a task que processa a direção
/// está ativa (`gTasks[i].func == input_func`), i.e. a bag está aberta aceitando
/// input. Fora disso é no-op, então não há clobber em cutscene nem chute de
/// frame. O A do loop, ao registrar uma borda, confirma a seleção já forçada.
/// Prêmio do cassino: força o cursor da lista de prêmios no alvo enquanto ela
/// está aberta (cursor máximo = o da lista). O mesmo struct de menu serve o
/// SIM/NÃO da confirmação, que tem outro máximo, então ele fica intocado.
fn force_prize_cursor(gba: &mut Gba, profile: &GameProfile, target: &TargetDef) {
    let HuntMethod::GameCornerPrize { index, .. } = target.method else {
        return;
    };
    let Some(menu) = profile.prize_menu else {
        return;
    };
    if gba.bus.read_u8(menu.max_addr) == menu.max {
        gba.bus.write_u8(menu.cursor_addr, index);
    }
}

/// Moedas do cassino do jogador (`None` se o jogo não tem o endereço mapeado ou
/// o save ainda não carregou). No FR/LG ficam cifradas com XOR pela chave do
/// SaveBlock2; os dois blocos são achados pelos ponteiros.
pub fn read_coins(gba: &mut Gba, profile: &GameProfile) -> Option<u16> {
    let store = profile.coins?;
    let block1 = gba.bus.read_u32(store.block1_ptr);
    let block2 = gba.bus.read_u32(store.block2_ptr);
    let in_ewram = |p: u32| (0x0200_0000..0x0204_0000).contains(&p);
    if !in_ewram(block1) || !in_ewram(block2) {
        return None;
    }
    let raw = gba.bus.read_u16(block1 + store.coins_offset);
    let key = gba.bus.read_u16(block2 + store.key_offset);
    Some(raw ^ key)
}

/// Tamanho do time gravado no save (`SaveBlock1.playerPartyCount`), ou `None`
/// se o jogo não tem o endereço mapeado ou o valor não faz sentido.
fn read_saved_party_count(gba: &mut Gba, profile: &GameProfile) -> Option<u8> {
    let count = read_save_u8(gba, profile.saved_party_count?)?;
    (count as u32 <= PARTY_SIZE).then_some(count)
}

/// Lê um byte do SaveBlock1 (`None` se ainda não há save carregado).
fn read_save_u8(gba: &mut Gba, at: SaveAddr) -> Option<u8> {
    let addr = match at {
        SaveAddr::Fixed(addr) => addr,
        SaveAddr::Ptr(ptr, offset) => {
            let block1 = gba.bus.read_u32(ptr);
            if !(0x0200_0000..0x0204_0000).contains(&block1) {
                return None;
            }
            block1 + offset
        }
    };
    Some(gba.bus.read_u8(addr))
}

/// Espécies (índice interno) com Flame Body ou Magma Armor na Gen 3: Magmar,
/// Slugma, Magcargo, Magby e Camerupt. Todas as habilidades delas valem, então
/// não é preciso ler qual o Pokémon tem. Tirado da tabela de status da ROM.
const HATCH_SPECIES: [u16; 5] = [126, 218, 219, 240, 340];

/// Passos que faltam pro próximo ovo do time chocar (`None` sem ovo no time, sem
/// save carregado ou em jogo não mapeado).
///
/// O contador da creche sobe 1 por passo. Quando chega a 255, o ovo com ciclos
/// perde um (dois com Flame Body/Magma Armor no time, no Emerald) e o que já
/// está em 0 choca.
fn egg_steps(gba: &mut Gba, profile: &GameProfile) -> Option<u32> {
    let counter = u32::from(read_save_u8(gba, profile.egg_step_counter?)?);
    let party: [Gen3Mon; PARTY_SIZE as usize] =
        std::array::from_fn(|i| read_mon(gba, profile.player_party + i as u32 * PARTY_SLOT_SIZE));
    let mons = || party.iter().filter(|m| m.valid);
    let cycles = mons().filter(|m| m.egg).map(|m| m.friendship).min()?;
    let faster =
        profile.hatch_abilities && mons().any(|m| !m.egg && HATCH_SPECIES.contains(&m.species));
    let rounds = u32::from(cycles).div_ceil(if faster { 2 } else { 1 });
    let to_next = (254 + 256 - counter) % 256 + 1;
    Some(to_next + rounds * 256)
}

fn force_starter_cursor(gba: &mut Gba, profile: &GameProfile, target: &TargetDef) {
    if target.method != HuntMethod::Starter {
        return;
    }
    let Some(menu) = profile.starter_menu else {
        return;
    };
    // `func` (offset 0 da struct Task) fica 8 bytes antes de `data[0]`. A lista
    // tem um func por revisão da ROM (mesmo game code, endereços diferentes).
    if !menu
        .input_funcs
        .contains(&gba.bus.read_u32(menu.cursor_addr - 8))
    {
        return; // menu não está aberto/aceitando direção
    }
    gba.bus.write_u8(menu.cursor_addr, target.cursor.value());
}

/// Leituras seguidas sem ovo até o contador sumir da tela.
const EGG_GONE_READS: u32 = 30;

/// Contador de passos pra chocar, pra mostrar na tela: a conta é a do
/// [`egg_steps`], sem os soluços que ela tem quando lida no meio de um frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct EggCounter {
    shown: Option<u32>,
    misses: u32,
}

impl EggCounter {
    /// Lê o jogo e devolve os passos que faltam; `Some(0)` = chocando agora,
    /// `None` = sem ovo no time.
    pub fn update(&mut self, gba: &mut Gba, profile: &GameProfile) -> Option<u32> {
        self.push(egg_steps(gba, profile))
    }

    fn push(&mut self, read: Option<u32>) -> Option<u32> {
        match read {
            // O jogo decifra o Pokémon no lugar pra regravar os ciclos, e nesse
            // instante o ovo parece inválido: segura o último valor.
            None => {
                self.misses += 1;
                if self.misses >= EGG_GONE_READS {
                    self.shown = None;
                }
            }
            // Contador em 255 com 0 ciclos: ou o último desconto acabou de sair
            // (vem de 257) ou o ovo está chocando (vem de menos de 256).
            Some(256) if self.shown.is_some_and(|s| s < 256) => {
                self.misses = 0;
                self.shown = Some(0);
            }
            // O contador já fechou 255, mas o ciclo ainda não foi descontado: a
            // conta sobe uma volta por um instante. Segura, a não ser que fique.
            Some(n)
                if n.is_multiple_of(256)
                    && self.shown.is_some_and(|s| n > s && n - s < 256)
                    && self.misses < EGG_GONE_READS =>
            {
                self.misses += 1;
            }
            some => {
                self.misses = 0;
                self.shown = some;
            }
        }
        self.shown
    }
}

/// Fórmula shiny da Gen 3.
/// Shiny se `(PID_hi ^ PID_lo ^ TID ^ SID) < 8`.
#[inline]
pub fn is_shiny_gen3(pid: u32, tid: u16, sid: u16) -> bool {
    shiny_value(pid, tid, sid) < 8
}

/// Valor bruto da fórmula shiny (`< 8` ⇒ shiny). Útil pra UI ("passou perto").
#[inline]
pub fn shiny_value(pid: u32, tid: u16, sid: u16) -> u16 {
    let pid_hi = (pid >> 16) as u16;
    let pid_lo = pid as u16;
    pid_hi ^ pid_lo ^ tid ^ sid
}

// ───────────────────────── leitura de Pokémon (Gen 3) ───────────────────────

/// Ordem das 4 sub-structs (Growth=0, Attacks=1, EVs=2, Misc=3) conforme
/// `PID % 24`. Cada linha lista os tipos na ordem em que aparecem na memória.
const SUBSTRUCT_ORDER: [[u8; 4]; 24] = [
    [0, 1, 2, 3],
    [0, 1, 3, 2],
    [0, 2, 1, 3],
    [0, 2, 3, 1],
    [0, 3, 1, 2],
    [0, 3, 2, 1],
    [1, 0, 2, 3],
    [1, 0, 3, 2],
    [1, 2, 0, 3],
    [1, 2, 3, 0],
    [1, 3, 0, 2],
    [1, 3, 2, 0],
    [2, 0, 1, 3],
    [2, 0, 3, 1],
    [2, 1, 0, 3],
    [2, 1, 3, 0],
    [2, 3, 0, 1],
    [2, 3, 1, 0],
    [3, 0, 1, 2],
    [3, 0, 2, 1],
    [3, 1, 0, 2],
    [3, 1, 2, 0],
    [3, 2, 0, 1],
    [3, 2, 1, 0],
];

/// Dados de um Pokémon Gen 3 lidos da RAM.
#[derive(Debug, Clone, Copy)]
pub struct Gen3Mon {
    /// Personality value (não-criptografado, offset 0x00).
    pub pid: u32,
    /// OT ID: TID nos 16 bits baixos, SID nos altos (offset 0x04).
    pub otid: u32,
    /// Espécie (índice interno), lida da sub-struct Growth descriptografada.
    pub species: u16,
    /// `true` se o checksum confere — ou seja, os dados são reais e frescos
    /// (não lixo de uma tentativa anterior nem memória zerada).
    pub valid: bool,
    /// `true` se é um ovo.
    pub egg: bool,
    /// Amizade; num ovo, os ciclos que faltam pra chocar.
    pub friendship: u8,
}

impl Gen3Mon {
    pub fn tid(&self) -> u16 {
        self.otid as u16
    }
    pub fn sid(&self) -> u16 {
        (self.otid >> 16) as u16
    }
}

/// Tamanho de um slot de party (`gPlayerParty`/`gEnemyParty`): a `struct Pokemon`
/// do Gen 3 tem 100 bytes — os 80 primeiros são o formato "boxed" que [`read_mon`]
/// entende (PID/OTID + 4 sub-structs + checksum); o resto é status/nível/stats de
/// batalha, que a caça não lê.
const PARTY_SLOT_SIZE: u32 = 100;
/// Número de slots numa party.
const PARTY_SIZE: u32 = 6;

/// Quais slots da party têm um Pokémon válido (checksum ok).
fn party_occupancy(gba: &mut Gba, party_base: u32) -> [bool; PARTY_SIZE as usize] {
    std::array::from_fn(|i| read_mon(gba, party_base + i as u32 * PARTY_SLOT_SIZE).valid)
}

/// Varre a party pela espécie dada, mas só nos slots que estavam **vazios** em
/// `baseline`; retorna o endereço-base do primeiro que casar. Usado pelo
/// [`HuntMethod::StaticGift`]: o presente cai no 1º slot livre do time, e um
/// Pokémon da mesma espécie que o jogador já tinha não é confundido com ele. O
/// reset zera a EWRAM, então não há presente "fantasma" de uma tentativa anterior.
fn find_new_party_mon(
    gba: &mut Gba,
    party_base: u32,
    species: u16,
    baseline: &[bool; PARTY_SIZE as usize],
) -> Option<u32> {
    (0..PARTY_SIZE)
        .filter(|&i| !baseline[i as usize])
        .find_map(|i| {
            let base = party_base + i * PARTY_SLOT_SIZE;
            let mon = read_mon(gba, base);
            (mon.valid && mon.species == species).then_some(base)
        })
}

/// Lê e descriptografa o Pokémon no endereço-base dado.
///
/// PID e OT ID ficam em claro nos primeiros 8 bytes. As 48 bytes seguintes são
/// 4 sub-structs de 12 bytes, cada palavra XOR com `key = PID ^ OTID`; a ordem
/// é dada por `PID % 24`. A espécie é o primeiro campo da sub-struct Growth.
pub fn read_mon(gba: &mut Gba, base: u32) -> Gen3Mon {
    let pid = gba.bus.read_u32(base);
    let otid = gba.bus.read_u32(base + 0x04);
    let stored_checksum = gba.bus.read_u16(base + 0x1C);
    let key = pid ^ otid;

    // Descriptografa as 12 palavras (48 bytes) e acumula o checksum.
    let mut words = [0u32; 12];
    let mut sum: u32 = 0;
    for (i, w) in words.iter_mut().enumerate() {
        let enc = gba.bus.read_u32(base + 0x20 + (i as u32) * 4);
        let dec = enc ^ key;
        *w = dec;
        sum = sum.wrapping_add(dec & 0xFFFF).wrapping_add(dec >> 16);
    }
    // pid==0 ⇒ slot vazio (ex.: time sem Pokémon antes de escolher o inicial):
    // não é um encontro real, mesmo que o checksum "bata" (0 == 0).
    let valid = pid != 0 && (sum as u16) == stored_checksum;

    // A espécie é o 1º halfword da sub-struct Growth (tipo 0).
    let order = SUBSTRUCT_ORDER[(pid % 24) as usize];
    let growth_slot = order.iter().position(|&t| t == 0).unwrap();
    let species = (words[growth_slot * 3] & 0xFFFF) as u16;
    let friendship = (words[growth_slot * 3 + 2] >> 8) as u8;
    let misc_slot = order.iter().position(|&t| t == 3).unwrap();
    let egg = words[misc_slot * 3 + 1] & (1 << 30) != 0;

    Gen3Mon {
        pid,
        otid,
        species,
        valid,
        egg,
        friendship,
    }
}

// ───────────────────────────── Hunter (loop) ────────────────────────────────

/// Resultado de uma checagem de encontro.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckResult {
    /// O encontro ainda não está pronto (dados inválidos / espécie errada).
    NotReady,
    /// Encontro pronto, mas não é shiny.
    NotShiny,
    /// ✨ Shiny!
    Shiny,
    /// Caça por espécie: o Pokémon escolhido apareceu (não é shiny).
    Found,
    /// Caça por espécie: só aparecem Pokémon de fora da lista do habitat
    /// escolhido, então o alvo nunca viria (grama em vez de água, outra vara).
    WrongSpot,
    /// Presente estático com o **time cheio**: o presente iria pro PC, onde a
    /// caça não o enxerga, e o A-mash seguiria até a tela de apelido. A caça
    /// deve parar e pedir pro jogador liberar um slot.
    PartyFull,
    /// Prêmio do cassino sem moedas suficientes: o jogo recusa a troca e nenhum
    /// Pokémon chega, então a caça entraria em loop. Ela para e avisa.
    NotEnoughCoins,
    /// Pesca: o SELECT não lança a vara (vara não registrada, personagem não
    /// está de frente pra água ou há uma mensagem aberta), ou a `Task_Fishing`
    /// não foi achada na ROM. A caça para e explica o preparo.
    CannotFish,
    /// Ovo: já há um ovo esperando na creche. O PID dele está decidido e gravado
    /// no save, então resetar não adianta: a caça para e pede pra resolver o ovo.
    EggWaiting,
    /// Ovo: a creche não tem dois Pokémon.
    DaycareEmpty,
    /// Ovo: o personagem não sai do lugar (sem espaço, batalha, mensagem).
    CannotWalk,
}

/// Driver da caça. Mantém o estado entre tentativas para a UI exibir.
pub struct Hunter {
    pub attempts: u64,
    pub found: bool,
    /// PID lido na última checagem (pra UI/log).
    pub last_pid: u32,
    /// Valor bruto da fórmula na última checagem (`< 8` ⇒ shiny).
    pub last_shiny_value: u16,
    /// Espécie (índice interno) lida no último encontro — confirma na UI que a
    /// caça parou no Pokémon certo.
    pub last_species: u16,
    /// Menor `shiny_value` já visto nesta caça (quão perto chegou de um shiny —
    /// `0xFFFF` = nada ainda). A UI mostra isso como "mais perto".
    pub best_shiny_value: u16,
    /// Número da tentativa em que o `best_shiny_value` aconteceu.
    pub best_attempt: u64,
    /// Frames já gastos na tentativa em andamento (controle do `tick`).
    frames_this_attempt: u32,
    /// Seed do RNG do jogo a injetar **nesta** tentativa (sorteada do PRNG do
    /// host). É o que de fato dá um PID diferente a cada reset — ver
    /// [`Hunter::maybe_inject_seed`].
    pending_seed: u32,
    /// `true` depois que `pending_seed` já foi escrito na RAM nesta tentativa
    /// (evita reinjetar a cada frame).
    seed_injected: bool,
    /// Último valor conhecido do `gRngValue` desde a injeção — base pra detectar
    /// um re-seed feito pelo próprio jogo (ver [`Hunter::maybe_inject_seed`]).
    last_rng: u32,
    /// Estado do PRNG do host (SplitMix64). Semeado no `new()` por entropia real
    /// (relógio + PID do processo), então **único por instância** — é isso que
    /// faz vários emuladores abertos juntos gerarem PIDs diferentes em vez de
    /// rodarem a mesma sequência determinística.
    rng_state: u64,
    /// Fase do loop de selvagem (só usada por [`HuntMethod::WildSpin`]).
    wild_phase: WildPhase,
    /// Contador de giro **persistente** (não zera entre tentativas). Dirige a
    /// direção do `drive_spin`; ao resumir depois da fuga ele é avançado pra
    /// próxima direção, garantindo que o 1º tap pós-batalha seja um giro (≠ a
    /// direção que o personagem ficou encarando) e não um passo.
    spin_frames: u32,
    /// Frames decorridos na fuga em andamento (dirige o `drive_flee`).
    flee_frames: u32,
    /// [`HuntMethod::StaticGift`]: slots do time ocupados quando o save carregou
    /// nesta tentativa (`None` até o time aparecer na RAM). O presente só conta
    /// num slot que estava vazio aqui.
    gift_baseline: Option<[bool; PARTY_SIZE as usize]>,
    /// Cassino: frame (da tentativa) em que começou o último toque de A.
    prize_tap: Option<u32>,
    /// Frame (da tentativa) em que a retrospectiva do FR/LG começou.
    recap_seen: Option<u32>,
    /// Pesca: endereço da `Task_Fishing` (thumb), procurado na ROM uma vez por
    /// caça. `None` = ainda não procurado; `Some(None)` = não achado.
    fish_func: Option<Option<u32>>,
    /// Pesca: o peixe fisgou (passo "on the hook"/"start encounter" visto) e a
    /// caça espera a batalha — a task some antes da transição e um SELECT
    /// nesse meio relançaria a vara.
    fish_hooked: bool,
    /// Pesca: frames no overworld sem a task de pesca (dirige o lançamento).
    fish_idle: u32,
    /// Pesca: SELECTs seguidos que não abriram a pesca.
    fish_misses: u32,
    /// Pesca: o A foi tocado no frame anterior (o jogo só aceita uma borda).
    fish_a_last: bool,
    /// Ovo: estado da tentativa em andamento.
    egg: EggRun,
    /// Caça por espécie: para no Pokémon escolhido em vez de esperar um shiny.
    goal: Option<wild::SpeciesGoal>,
    /// Caça por espécie: encontros seguidos de fora da lista do habitat.
    strangers: u32,
}

/// Encontros seguidos de fora da lista até a caça por espécie desistir. Mais que
/// um: um lendário errante ou uma aparição em massa também não estão na lista.
const MAX_STRANGERS: u32 = 5;

/// Estado de uma tentativa da caça de ovo ([`HuntMethod::DaycareEgg`]).
#[derive(Debug, Clone, Copy, Default)]
struct EggRun {
    /// Frames desde que o mapa carregou.
    map_frames: u32,
    /// Contador de passos da creche no último frame.
    steps: u32,
    /// Já andou ao menos um passo nesta tentativa.
    walked: bool,
    /// Frames desde o último passo contado.
    idle: u32,
    /// Direção atual (índice em [`EGG_DIRS`]).
    dir: usize,
    /// Frames desde a última troca de direção.
    dir_frames: u32,
}

// ──────────────────────────── Ovo da creche ──────────────────────────────

/// Bytes de um pai na creche (`struct DaycareMon`).
const DAYCARE_MON_SIZE: u32 = 0x8C;
/// Offset dos passos do 2º pai (o contador que decide quando tentar o ovo).
const DAYCARE_STEPS: u32 = 2 * DAYCARE_MON_SIZE - 4;
/// Offset do PID do ovo esperando (`offspringPersonality`; 0 = sem ovo).
const DAYCARE_EGG_PID: u32 = 2 * DAYCARE_MON_SIZE;
/// Ordem das direções da caminhada, em pares opostos (`i ^ 1`): depois de um
/// passo, volta pro tile de onde saiu, que com certeza está livre.
const EGG_DIRS: [Button; 4] = [Button::Right, Button::Left, Button::Up, Button::Down];
/// Frames com o mapa carregado antes de ler a creche: ao continuar o save, o
/// SaveBlock1 muda de lugar e por um frame o ponteiro aponta pra lixo.
const EGG_SETTLE_FRAMES: u32 = 30;
/// Frames sem dar um passo até tentar a próxima direção.
const EGG_BLOCKED_FRAMES: u32 = 40;
/// Frames sem dar um passo até desistir. Folgado: uma ligação do PokéNav trava o
/// personagem até o texto acabar.
const EGG_STUCK_FRAMES: u32 = 1800;

/// O que a creche tem agora.
#[derive(Debug, Clone, Copy)]
struct DaycareState {
    parents: bool,
    steps: u32,
    egg_pid: u32,
}

/// Lê a creche do save carregado (`None` se ainda não há save na RAM).
fn read_daycare(gba: &mut Gba, dc: &Daycare) -> Option<DaycareState> {
    let block1 = gba.bus.read_u32(dc.block1_ptr);
    if !(0x0200_0000..0x0204_0000).contains(&block1) {
        return None;
    }
    let base = block1 + dc.offset;
    Some(DaycareState {
        parents: (0..2).all(|i| read_mon(gba, base + i * DAYCARE_MON_SIZE).valid),
        steps: gba.bus.read_u32(base + DAYCARE_STEPS),
        egg_pid: gba.bus.read_u32(base + DAYCARE_EGG_PID),
    })
}

// ─────────────────────────────── Pesca ───────────────────────────────────

/// Código da `Task_Fishing` (`while (sFishingStateFuncs[tStep](task));`) — o
/// mesmo byte a byte nos cinco jogos e revisões conferidos (E, FR/LG rev 1, R/S
/// rev 2). Os bytes `0x1E..0x22` são o `bl` pro `_call_via_r1`, relativo, então
/// não entram na comparação. Depois do código vem o literal pool: a tabela de
/// estados em `+0x30` e o `gTasks` do jogo em `+0x34`, que confirma o achado.
const FISHING_TASK_CODE: [u8; 0x30] = [
    0x30, 0xB5, 0x00, 0x06, 0x00, 0x0E, 0x0A, 0x4D, 0x0A, 0x4A, 0x81, 0x00, 0x09, 0x18, 0xC9, 0x00,
    0x8C, 0x18, 0x08, 0x21, 0x60, 0x5E, 0x80, 0x00, 0x40, 0x19, 0x01, 0x68, 0x20, 0x1C, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x06, 0x00, 0x28, 0xF4, 0xD1, 0x30, 0xBC, 0x01, 0xBC, 0x00, 0x47, 0x00, 0x00,
];
/// Trecho do [`FISHING_TASK_CODE`] que é o `bl` (ignorado na comparação).
const FISHING_TASK_BL: std::ops::Range<usize> = 0x1E..0x22;

/// Procura a `Task_Fishing` na ROM e devolve o endereço dela como aparece em
/// `gTasks[i].func` (thumb, bit 0 ligado). Exige o `gTasks` do perfil no literal
/// pool, então um trecho parecido de outra função não passa.
pub fn find_fishing_task(rom: &[u8], tasks: u32) -> Option<u32> {
    let pool = tasks.to_le_bytes();
    (0..rom.len().saturating_sub(0x38))
        .step_by(4)
        .find(|&o| {
            rom[o..o + 0x30]
                .iter()
                .zip(FISHING_TASK_CODE)
                .enumerate()
                .all(|(i, (&b, c))| FISHING_TASK_BL.contains(&i) || b == c)
                && rom[o + 0x34..o + 0x38] == pool
        })
        .map(|o| 0x0800_0001 + o as u32)
}

/// Tamanho de uma `Task` em `gTasks`.
const TASK_SIZE: u32 = 40;
/// Quantas tasks cabem em `gTasks`.
const TASK_COUNT: u32 = 16;

/// Passo atual (`tStep` = `data[0]`) da task de pesca ativa, se houver.
fn fishing_step(gba: &mut Gba, tasks: u32, func: u32) -> Option<u16> {
    (0..TASK_COUNT).find_map(|i| {
        let task = tasks + i * TASK_SIZE;
        let active = gba.bus.read_u8(task + 4) != 0 && gba.bus.read_u32(task) == func;
        active.then(|| gba.bus.read_u16(task + 8))
    })
}

/// Passos da `Task_Fishing` (enum do decomp, igual nos cinco jogos). Nos "..."
/// (`SHOW_DOTS`) um A espanta o peixe; em `WAIT_FOR_A` o A tem que sair na hora
/// (a janela é de poucos frames).
const FISH_WAIT_FOR_A: u16 = 7;
/// "Um Pokémon fisgou!" — daqui o encontro sai sozinho depois do texto.
const FISH_MON_ON_HOOK: u16 = 9;
/// Primeiro passo com texto esperando A (fisgou, ou "nem uma beliscada", "ele
/// fugiu", "nada aqui"). Do 9 ao último, o A só avança o texto.
const FISH_TEXT_FIRST: u16 = FISH_MON_ON_HOOK;
/// Último passo da task (`END_NO_MON`).
const FISH_TEXT_LAST: u16 = 15;
/// Ritmo dos toques de A nos textos da pesca (1 frame a cada N).
const FISH_TEXT_TAP_EVERY: u32 = 8;
/// Frames de folga no overworld antes de (re)lançar a vara, e o intervalo entre
/// tentativas de lançamento. A task nasce 1 frame depois do SELECT.
const FISH_CAST_DELAY: u32 = 10;
const FISH_CAST_RETRY: u32 = 90;
/// SELECTs seguidos sem a pesca abrir até a caça desistir (vara não registrada,
/// longe da água, mensagem aberta).
const FISH_MAX_MISSES: u32 = 4;
/// Teto de espera pela batalha depois da fisgada (no Emerald, ~160 frames).
const FISH_HOOK_TIMEOUT: u32 = 600;

/// Frame (contado desde o reset) em que injetamos a seed do RNG do jogo. Tem que
/// cair *depois* de o jogo inicializar `gRngValue` no boot e *antes* de o PID do
/// encontro ser sorteado. Medido empiricamente no Emerald: a janela segura vai
/// de ~60 a ~500 frames (o PID é rolado entre 500 e 800); 200 fica folgado nas
/// duas pontas.
const SEED_INJECT_FRAME: u32 = 200;
/// Máximo de chamadas a `Random()` que um frame pode fazer pra o valor novo do
/// `gRngValue` ainda contar como "o mesmo RNG avançando" (e não um re-seed). Bem
/// acima do que telas normais consomem; um falso "re-seed" só reinjeta uma seed
/// nova do host, o que é inofensivo.
const MAX_RNG_STEPS_PER_FRAME: u32 = 4096;

/// Um passo do LCG da Gen 3 (`Random()` do jogo).
fn lcg_next(seed: u32) -> u32 {
    seed.wrapping_mul(0x41C6_4E6D).wrapping_add(0x6073)
}

/// `to` sai de `from` em até `max_steps` passos do LCG? `false` ⇒ alguém escreveu
/// um valor novo no RNG (re-seed).
fn lcg_reachable(from: u32, to: u32, max_steps: u32) -> bool {
    let mut s = from;
    for _ in 0..=max_steps {
        if s == to {
            return true;
        }
        s = lcg_next(s);
    }
    false
}
/// Largura de cada meio-ciclo do tap de A (8 pressionado / 8 solto). Cadência
/// fixa: a entropia agora vem da seed injetada, não mais do timing.
const MASH_PERIOD: u32 = 8;

/// Cassino: fora de texto esperando/lista aberta, o A só é tocado depois desta
/// pausa (frames). Cobre o "Qual prêmio?" escrevendo na velocidade de texto mais
/// lenta (27 letras × 8 frames), pra nenhum toque cair no meio dele.
const PRIZE_IDLE_GAP: u32 = 240;

/// Retrospectiva do FR/LG: o B só é lido uns frames depois de ela começar; um
/// toque no primeiro frame é ignorado. Se não pegar, repete a cada
/// [`RECAP_RETRY`] frames.
const RECAP_SKIP_DELAY: u32 = 5;
const RECAP_RETRY: u32 = 64;

/// Frame (desde o reset) a partir do qual o [`HuntMethod::SoftResetApproach`]
/// começa a tentar o passo de aproximação. Antes disso o jogo ainda está no
/// título/menu de arquivo — telas de menu **vertical**, onde ◄/► são inertes, e
/// onde um ▲/▼ perdido é corrigido pelo A-mash na tentativa seguinte. Como o
/// passo é retentado em ciclo até o encontro (ou o timeout), começar cedo demais
/// não quebra nada: só gasta alguns frames.
const APPROACH_START_FRAME: u32 = 300;
/// Frames com a direção **segurada** em cada tentativa de passo. Tem que passar
/// do giro: o jogo primeiro vira o personagem e só o faz andar se a direção
/// continuar segurada depois disso (o oposto do tap de 1 frame do `WildSpin`,
/// que existe justamente pra NÃO andar).
const APPROACH_HOLD_FRAMES: u32 = 16;
/// Frames com o D-pad solto entre uma tentativa de passo e a próxima — é a janela
/// em que o A-mash avança o diálogo/cutscene da aproximação do lendário.
const APPROACH_GAP_FRAMES: u32 = 24;
/// Janela total de um ciclo de aproximação (segura + solta).
const APPROACH_CYCLE_FRAMES: u32 = APPROACH_HOLD_FRAMES + APPROACH_GAP_FRAMES;

/// Botão do D-pad correspondente à direção de aproximação. (O mapeamento vive
/// aqui, não em `games`, pra manter aquele módulo como dado puro sem depender do
/// core.)
fn approach_button(dir: Approach) -> Button {
    match dir {
        Approach::Left => Button::Left,
        Approach::Right => Button::Right,
        Approach::Up => Button::Up,
        Approach::Down => Button::Down,
    }
}

/// No [`HuntMethod::WildSpin`] a caça **não anda** — só muda a direção que o
/// personagem encara (gira no lugar). Confirmado na ROM real: cada mudança de
/// direção já conta pro sorteio de encontro, sem sair do tile da grama.
///
/// Por isso damos **taps curtos** (`WILD_TAP_FRAMES`, 1 frame) seguidos de um
/// respiro (`WILD_GAP_FRAMES`), ciclando as direções. O segredo de só girar (e
/// nunca dar o passo): o jogo gira o personagem no 1º frame em que a direção
/// difere da que ele encara, e só **anda** se a direção seguir segurada *depois*
/// do giro. Tap de 1 frame ⇒ vira e solta antes disso ⇒ fica no mesmo tile.
/// (Segurar demais foi o que antes fazia ele andar e sair da moita.) Valores de
/// partida — ajuste se algum giro não registrar (suba o tap) ou se ele andar
/// (baixe o tap).
const WILD_TAP_FRAMES: u32 = 1;
/// Frames com o D-pad solto entre um tap e o próximo (o respiro).
const WILD_GAP_FRAMES: u32 = 3;
/// Janela total por direção (tap + respiro).
const WILD_TURN_FRAMES: u32 = WILD_TAP_FRAMES + WILD_GAP_FRAMES;

/// Ordem do ciclo de direções no [`HuntMethod::WildSpin`]: ►/▲/◄/▼. Como são taps
/// curtos, é giro puro — o personagem nunca sai do tile da grama.
const WILD_DIRS: [Button; 4] = [Button::Right, Button::Up, Button::Left, Button::Down];

/// Valor de `facingDirection` (ver [`GameProfile::player_facing`]) que a
/// direção do D-pad produz: 1 ▼, 2 ▲, 3 ◄, 4 ►.
fn facing_of(dir: Button) -> u8 {
    match dir {
        Button::Down => 1,
        Button::Up => 2,
        Button::Left => 3,
        Button::Right => 4,
        _ => 0,
    }
}

/// Inputs da fuga (Marco 2), em ciclo: **B** (sai de um eventual submenu / avança
/// texto) → **▼ ►** (leva o cursor pro CORRER, canto inferior-direito) → **A**
/// (confirma CORRER / avança texto). O B antes do A é o seguro: se um A errado
/// tiver aberto o menu de golpes, o B volta pro menu de ação antes do próximo A —
/// então a fuga nunca acaba atacando.
///
/// Com o cursor do menu mapeado ([`GameProfile::action_cursor`]) o **A só sai com
/// o cursor em CORRER**; nos outros casos vira B. Às cegas havia uma janela sem
/// saída: se o menu ficava ativo entre o ▼ e o ►, só o ► contava (LUTAR → BAG) e
/// o A abria a bag — onde o ciclo trocava de bolso e nunca mais fechava.
const FLEE_INPUTS: [Button; 4] = [Button::B, Button::Down, Button::Right, Button::A];
/// Valor do cursor do menu de ação com CORRER selecionado.
const ACTION_RUN: u8 = 3;
/// Frames de tap dentro de cada passo da fuga.
const FLEE_TAP_FRAMES: u32 = 2;
/// Frames com tudo solto entre um passo da fuga e o próximo.
const FLEE_GAP_FRAMES: u32 = 4;
/// Janela total por passo da fuga (tap + respiro).
const FLEE_STEP_FRAMES: u32 = FLEE_TAP_FRAMES + FLEE_GAP_FRAMES;

/// Todos os botões que a caça de selvagem e a de pesca dirigem (pra soltar de
/// uma vez).
const WILD_ALL_BUTTONS: [Button; 7] = [
    Button::A,
    Button::B,
    Button::Select,
    Button::Up,
    Button::Down,
    Button::Left,
    Button::Right,
];

/// Fase do loop de selvagem ([`HuntMethod::WildSpin`], Marco 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum WildPhase {
    /// Girando no overworld à espera do encontro.
    #[default]
    Spinning,
    /// Em batalha, fugindo (não-shiny ou espécie errada) pra voltar a girar.
    Fleeing,
}

/// O jogo está em batalha agora? Lê o flag mapeado no perfil (ex.: `gMain.inBattle`
/// no Emerald). Sem flag mapeado ⇒ assume `false` (a caça de selvagem com fuga não
/// funciona nesse jogo).
fn in_battle(gba: &mut Gba, profile: &GameProfile) -> bool {
    match profile.battle_flag {
        Some((addr, mask)) => gba.bus.read_u8(addr) & mask != 0,
        None => false,
    }
}

impl Hunter {
    pub fn new() -> Self {
        let mut h = Self {
            attempts: 0,
            found: false,
            last_pid: 0,
            last_shiny_value: 0xFFFF,
            last_species: 0,
            best_shiny_value: 0xFFFF,
            best_attempt: 0,
            frames_this_attempt: 0,
            pending_seed: 0,
            seed_injected: false,
            last_rng: 0,
            rng_state: Self::host_seed(),
            wild_phase: WildPhase::Spinning,
            spin_frames: 0,
            flee_frames: 0,
            gift_baseline: None,
            prize_tap: None,
            recap_seen: None,
            fish_func: None,
            fish_hooked: false,
            fish_idle: 0,
            fish_misses: 0,
            fish_a_last: false,
            egg: EggRun::default(),
            goal: None,
            strangers: 0,
        };
        // Sorteia a seed da 1ª tentativa já no boot (a 1ª caça não passa por
        // soft_reset antes do primeiro encontro).
        h.reroll_seed();
        h
    }

    /// Caça por espécie: use com o alvo de selvagem ou de pesca
    /// ([`wild::Habitat::method`]). Para quando a espécie aparece; um shiny de
    /// qualquer outra também para a caça, porque fugir dele seria perdê-lo.
    pub fn for_species(goal: wild::SpeciesGoal) -> Self {
        Self {
            goal: Some(goal),
            ..Self::new()
        }
    }

    /// A espécie procurada, se esta é uma caça por espécie.
    pub fn goal(&self) -> Option<&wild::SpeciesGoal> {
        self.goal.as_ref()
    }

    /// A caça achou, e o que achou é shiny.
    pub fn found_shiny(&self) -> bool {
        self.found && self.last_shiny_value < 8
    }

    /// Chance (0 a 1) de a caça já ter dado certo com os encontros até aqui.
    pub fn cumulative_chance(&self) -> f64 {
        let each = match &self.goal {
            Some(goal) => f64::from(goal.mon.chance) / 100.0,
            None => 1.0 / 8192.0,
        };
        1.0 - (1.0 - each).powi(self.attempts.min(i32::MAX as u64) as i32)
    }

    /// Caça por espécie: decide pelo selvagem que acabou de ser conferido.
    fn judge_species(&mut self) -> Option<CheckResult> {
        let goal = self.goal.as_ref()?;
        if self.last_species == goal.mon.species {
            self.found = true;
            return Some(CheckResult::Found);
        }
        if goal.residents.contains(&self.last_species) {
            self.strangers = 0;
        } else {
            self.strangers += 1;
        }
        (self.strangers >= MAX_STRANGERS).then_some(CheckResult::WrongSpot)
    }

    /// Semente de entropia **real** do host: instante atual (nanos) misturado com
    /// o PID do processo. Dois emuladores abertos no mesmo instante ainda diferem
    /// pelo PID, então cada instância parte de um ponto distinto do PRNG.
    ///
    /// Mistura também um **contador global** do processo: no Windows o relógio só
    /// anda de 100 em 100 ns, e duas instâncias criadas em sequência no mesmo
    /// processo pegavam o mesmo instante (e o mesmo PID) ⇒ a mesma seed. O
    /// contador garante que cada `Hunter::new()` do processo parta de um ponto
    /// distinto, independente da resolução do relógio.
    fn host_seed() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static INSTANCE: AtomicU64 = AtomicU64::new(0);
        let n = INSTANCE.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        nanos
            ^ ((std::process::id() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
            ^ n.wrapping_mul(0xD1B5_4A32_D192_ED03)
    }

    /// Próximo valor do PRNG do host (SplitMix64). Não-periódico na prática
    /// (período 2⁶⁴) e semeado por entropia real — substitui a antiga fórmula
    /// `attempts % 300`, que repetia a cada 300 tentativas e era idêntica entre
    /// instâncias.
    fn next_rng(&mut self) -> u64 {
        self.rng_state = self.rng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Sorteia, do PRNG do host, a seed do RNG do jogo pra próxima tentativa.
    /// Como vem de um PRNG de período 2⁶⁴ semeado por instância, nunca repete em
    /// ciclo nem coincide entre emuladores — cada tentativa pega um ponto
    /// independente do espaço de 2³² PIDs.
    fn reroll_seed(&mut self) {
        self.pending_seed = self.next_rng() as u32;
        self.seed_injected = false;
    }

    /// No frame certo da tentativa, escreve `pending_seed` em `gRngValue` do jogo
    /// (endereço no perfil). É a fonte de entropia da caça: sem isso o RNG do
    /// Emerald é determinístico (seed fixa no boot) e todo reset, com o mesmo
    /// roteiro de inputs, geraria o **mesmo** PID — medido: 1 único PID em 20
    /// resets. Com a injeção: 20/20 distintos. Jogos sem `rng_addr` não têm
    /// entropia (a caça vira determinística).
    ///
    /// **Re-seed do jogo**: depois da injeção, vigia o `gRngValue` a cada frame.
    /// Se o valor novo não for alcançável a partir do anterior por passos do LCG,
    /// o jogo re-semeou por conta própria — e a nossa seed se perdeu. FireRed/
    /// LeafGreen fazem isso ao sair da tela de título (`SeedRngAndSetTrainerId`,
    /// seed = Timer1, que no emulador é sempre igual): medido no frame ~338, depois
    /// da injeção no 200 e antes do PID (~900). Sem isso o FRLG dava o **mesmo PID
    /// em toda tentativa**. Aí injetamos de novo, com seed nova do host.
    fn maybe_inject_seed(&mut self, gba: &mut Gba, profile: &GameProfile) {
        let Some(addr) = profile.rng_addr else {
            return;
        };
        if !self.seed_injected {
            if self.frames_this_attempt == SEED_INJECT_FRAME {
                gba.bus.write_u32(addr, self.pending_seed);
                self.last_rng = self.pending_seed;
                self.seed_injected = true;
            }
            return;
        }
        let now = gba.bus.read_u32(addr);
        if lcg_reachable(self.last_rng, now, MAX_RNG_STEPS_PER_FRAME) {
            self.last_rng = now;
        } else {
            let seed = self.next_rng() as u32;
            gba.bus.write_u32(addr, seed);
            self.last_rng = seed;
        }
    }

    /// Power-cycle do console (preserva o Flash). Volta o jogo à tela de título;
    /// daí o `tick`/`advance_to_encounter` amassa A até a batalha. Sorteia uma
    /// nova seed pra próxima tentativa render um PID diferente.
    /// Se o A deve estar pressionado neste frame. Normal: toques de
    /// [`MASH_PERIOD`] frames (pressiona/solta). Prêmio do cassino: toque de
    /// [`MASH_PERIOD`] frames só com texto esperando, com a lista de prêmios
    /// aberta (cursor já forçado) ou depois de [`PRIZE_IDLE_GAP`] frames sem
    /// toque — ver [`crate::games::PrizeMenu::text_wait`].
    fn press_a(&mut self, gba: &mut Gba, profile: &GameProfile, target: &TargetDef) -> bool {
        let f = self.frames_this_attempt;
        let (HuntMethod::GameCornerPrize { .. }, Some(menu)) = (target.method, profile.prize_menu)
        else {
            return (f / MASH_PERIOD).is_multiple_of(2);
        };
        if let Some(t) = self.prize_tap {
            let since = f - t;
            if since < MASH_PERIOD {
                return true; // segurando o toque atual
            }
            if since < 2 * MASH_PERIOD {
                return false; // solta antes de poder tocar de novo
            }
        }
        let waiting = gba.bus.read_u8(menu.text_wait.0) == menu.text_wait.1;
        let list_open = gba.bus.read_u8(menu.max_addr) == menu.max;
        let idle = self.prize_tap.is_none_or(|t| f - t >= PRIZE_IDLE_GAP);
        if waiting || list_open || idle {
            self.prize_tap = Some(f);
            return true;
        }
        false
    }

    /// Retrospectiva do FR/LG ([`GameProfile::quest_log`]): enquanto ela roda,
    /// toca B pra pulá-la (o A fica solto). Devolve `true` se ela está rodando.
    fn drive_recap_skip(&mut self, gba: &mut Gba, profile: &GameProfile) -> bool {
        let Some(flag) = profile.quest_log else {
            return false;
        };
        if gba.bus.read_u8(flag) != 1 {
            gba.bus.io.joypad.set_button(Button::B, false);
            return false;
        }
        let f = self.frames_this_attempt;
        let start = *self.recap_seen.get_or_insert(f);
        let since = f - start;
        let tap =
            since >= RECAP_SKIP_DELAY && (since - RECAP_SKIP_DELAY) % RECAP_RETRY < MASH_PERIOD;
        gba.bus.io.joypad.set_button(Button::B, tap);
        true
    }

    pub fn soft_reset(&mut self, gba: &mut Gba) {
        // Solta tudo antes do reset: sem isso um passo de aproximação em curso
        // (ou o A do mash) vazaria segurado pra tela de título da tentativa nova.
        self.clear_inputs(gba);
        gba.reset();
        self.frames_this_attempt = 0;
        self.gift_baseline = None;
        self.prize_tap = None;
        self.recap_seen = None;
        self.egg = EggRun::default();
        self.reroll_seed();
    }

    /// Avança a emulação "amassando" A e Start (passa título → continuar →
    /// diálogos → batalha) até o alvo carregar válido na RAM, ou estourar
    /// `max_frames`. Retorna `true` se o encontro ficou pronto.
    pub fn advance_to_encounter(
        &mut self,
        gba: &mut Gba,
        profile: &GameProfile,
        target: &TargetDef,
        max_frames: u32,
    ) -> bool {
        self.frames_this_attempt = 0;
        self.seed_injected = false;
        self.gift_baseline = None;
        self.prize_tap = None;
        self.recap_seen = None;
        for _ in 0..max_frames {
            self.maybe_inject_seed(gba, profile);
            // Força o cursor do inicial pro alvo quando a bag está aberta (no-op
            // pros demais alvos/telas).
            force_starter_cursor(gba, profile, target);
            force_prize_cursor(gba, profile, target);
            // Passo em direção ao lendário que não espera interação (no-op nos
            // demais métodos).
            self.drive_approach(gba, target);
            // Tapa A (ver `tick`): cobre título → continuar → bag → diálogos.
            let in_recap = self.drive_recap_skip(gba, profile);
            let press = !in_recap && self.press_a(gba, profile, target);
            gba.bus.io.joypad.set_button(Button::A, press);
            gba.run_frame();
            self.frames_this_attempt += 1;

            if self.observe_gift_party(gba, profile, target) == Some(CheckResult::PartyFull) {
                self.clear_inputs(gba);
                return false;
            }
            if self.ready_base(gba, profile, target).is_some() {
                self.clear_inputs(gba);
                return true;
            }
        }
        false
    }

    /// [`HuntMethod::StaticGift`]: fotografa quais slots do time estão ocupados
    /// assim que o time aparece na RAM (save carregado, ou já em jogo na 1ª
    /// tentativa) — o presente só vai contar num slot que estava vazio. Time
    /// cheio ⇒ `Some(PartyFull)`: o presente iria pro PC, invisível pra caça, e o
    /// A-mash seguiria até a tela de apelido. No-op nos demais métodos.
    fn observe_gift_party(
        &mut self,
        gba: &mut Gba,
        profile: &GameProfile,
        target: &TargetDef,
    ) -> Option<CheckResult> {
        if !target.method.is_gift() || self.gift_baseline.is_some() {
            return None;
        }
        let mut occ = party_occupancy(gba, profile.player_party);
        if !occ[0] {
            return None; // time ainda não carregou (título/menu de arquivo)
        }
        if occ.iter().all(|&v| v) {
            return Some(CheckResult::PartyFull);
        }
        // O time em RAM pode já trazer o próprio presente: no inicial do FR/LG o
        // save tem o time vazio, então o 1º Pokémon a aparecer É o presente — e
        // fotografá-lo como "já estava aí" fazia a caça nunca o achar e o A-mash
        // seguir até a tela de apelido. O tamanho do time gravado no save diz o
        // que o jogador de fato já tinha.
        if let Some(saved) = read_saved_party_count(gba, profile) {
            occ = std::array::from_fn(|i| i < saved as usize);
        }
        // Prêmio do cassino: com o save carregado, as moedas já dá pra ler.
        if let HuntMethod::GameCornerPrize { price, .. } = target.method {
            if read_coins(gba, profile).is_some_and(|coins| coins < price) {
                return Some(CheckResult::NotEnoughCoins);
            }
        }
        self.gift_baseline = Some(occ);
        None
    }

    /// Resolve o endereço-base do Pokémon-alvo **se** o encontro está pronto,
    /// senão `None`. É também o teste de "encontro pronto" (`.is_some()`):
    ///
    /// - [`HuntMethod::StaticGift`]: varre `gPlayerParty` pela espécie, só nos
    ///   slots que estavam livres quando o save carregou — o presente cai no 1º
    ///   slot livre, e um da mesma espécie que já estava no time não conta.
    /// - Demais métodos: lê o slot fixo (player/enemy slot 0) e exige checksum
    ///   válido e, se o alvo especificar espécie, que ela bata.
    fn ready_base(&self, gba: &mut Gba, profile: &GameProfile, target: &TargetDef) -> Option<u32> {
        if target.method.is_gift() {
            let baseline = self.gift_baseline?;
            return find_new_party_mon(gba, profile.player_party, target.species, &baseline);
        }
        let base = profile.target_base(target);
        let mon = read_mon(gba, base);
        (mon.valid && (target.species == 0 || mon.species == target.species)).then_some(base)
    }

    /// Checa o slot do alvo contra a fórmula shiny, usando o TID/SID do líder do
    /// time do jogador. Atualiza o estado pra UI.
    pub fn check(
        &mut self,
        gba: &mut Gba,
        profile: &GameProfile,
        target: &TargetDef,
        base: u32,
    ) -> CheckResult {
        let target_mon = read_mon(gba, base);
        if !target_mon.valid {
            return CheckResult::NotReady;
        }
        // TID/SID do JOGADOR vêm do OT ID do líder do seu time.
        let otid = read_mon(gba, profile.player_party).otid;
        self.judge(target, target_mon.pid, target_mon.species, otid)
    }

    /// Conta a tentativa e aplica a fórmula shiny ao PID. Atualiza o estado pra UI.
    fn judge(&mut self, target: &TargetDef, pid: u32, species: u16, otid: u32) -> CheckResult {
        self.attempts += 1;
        self.last_pid = pid;
        self.last_species = species;
        self.last_shiny_value = shiny_value(pid, otid as u16, (otid >> 16) as u16);

        // Recorde de "quão perto" — menor valor já visto e em que tentativa.
        if self.last_shiny_value < self.best_shiny_value {
            self.best_shiny_value = self.last_shiny_value;
            self.best_attempt = self.attempts;
        }

        if self.last_shiny_value < 8 {
            self.found = true;
            log::info!(
                "✨ SHINY {} após {} tentativas! PID={:08X}",
                target.name,
                self.attempts,
                pid
            );
            CheckResult::Shiny
        } else {
            CheckResult::NotShiny
        }
    }

    /// Passo **não-bloqueante** da caça, pra rodar 1×/update da UI sem travá-la.
    ///
    /// Avança até `batch` frames amassando A/Start. Quando o encontro carrega,
    /// checa shiny: se for, marca `found` e para (a UI pausa na tela do shiny);
    /// se não, faz soft-reset e a próxima chamada recomeça. Se a tentativa
    /// passar de `attempt_timeout` frames sem chegar ao encontro, reseta também
    /// (evita travar numa tela inesperada).
    pub fn tick(
        &mut self,
        gba: &mut Gba,
        profile: &GameProfile,
        target: &TargetDef,
        batch: u32,
        attempt_timeout: u32,
    ) -> CheckResult {
        if self.found {
            return if self.found_shiny() {
                CheckResult::Shiny
            } else {
                CheckResult::Found
            };
        }
        if matches!(target.method, HuntMethod::WildSpin | HuntMethod::Fishing) {
            return self.wild_tick(gba, profile, target, batch);
        }
        if target.method == HuntMethod::DaycareEgg {
            return self.egg_tick(gba, profile, target, batch);
        }

        for _ in 0..batch {
            // No frame certo, injeta a seed do RNG do jogo (a entropia da caça).
            self.maybe_inject_seed(gba, profile);

            // Com a bag aberta, força o cursor pro inicial alvo (malha fechada);
            // no-op nas demais telas e pros demais alvos.
            force_starter_cursor(gba, profile, target);
            force_prize_cursor(gba, profile, target);

            // Passo em direção ao lendário que vem pra cima do jogador em vez de
            // esperar um A (no-op nos demais métodos).
            self.drive_approach(gba, target);

            // Tapa A (8 frames pressionado / 8 solto): confirma no título,
            // escolhe "Continuar", abre a bag, confirma o inicial (já forçado) e
            // avança diálogos — tudo com A. Tap (não segurar) pra cada prompt
            // registrar uma borda de tecla.
            let in_recap = self.drive_recap_skip(gba, profile);
            let press = !in_recap && self.press_a(gba, profile, target);
            gba.bus.io.joypad.set_button(Button::A, press);
            gba.run_frame();
            self.frames_this_attempt += 1;

            if let Some(stop) = self.observe_gift_party(gba, profile, target) {
                self.clear_inputs(gba);
                return stop;
            }

            if let Some(base) = self.ready_base(gba, profile, target) {
                self.clear_inputs(gba);
                let result = self.check(gba, profile, target, base);
                if result != CheckResult::Shiny {
                    self.soft_reset(gba);
                }
                return result;
            }

            if self.frames_this_attempt >= attempt_timeout {
                self.soft_reset(gba);
                return CheckResult::NotReady;
            }
        }
        CheckResult::NotReady
    }

    /// Passo da caça de **selvagem** ([`HuntMethod::WildSpin`]): sem reset, loop
    /// automático (Marco 2). Máquina de estados em duas fases:
    ///
    /// - **Spinning** (overworld): injeta a seed da tentativa e gira no lugar (ver
    ///   [`Hunter::drive_spin`]). Quando `gMain.inBattle` liga, o selvagem carregou:
    ///   se for a espécie-alvo (ou alvo "qualquer"), checa o shiny — shiny ⇒ para;
    ///   senão entra em **Fleeing**. Espécie errada também vai pra **Fleeing** (sem
    ///   contar tentativa).
    /// - **Fleeing** (batalha): toca a sequência de fuga (ver [`Hunter::drive_flee`])
    ///   até `inBattle` desligar; aí resume o giro na **próxima** direção do ciclo
    ///   (ver [`Hunter::resume_spin`]) — o personagem volta encarando a direção em
    ///   que entrou na batalha, então pular pra próxima evita um passo acidental.
    fn wild_tick(
        &mut self,
        gba: &mut Gba,
        profile: &GameProfile,
        target: &TargetDef,
        batch: u32,
    ) -> CheckResult {
        let base = profile.target_base(target);

        for _ in 0..batch {
            match self.wild_phase {
                WildPhase::Spinning => {
                    if in_battle(gba, profile) {
                        // Batalha começou: para de girar e decide pelo selvagem.
                        self.clear_inputs(gba);
                        let mon = read_mon(gba, base);
                        if !mon.valid {
                            // Dados do selvagem ainda assentando — espera um frame.
                            gba.run_frame();
                            continue;
                        }
                        // Shiny de qualquer espécie vale, até na caça por espécie:
                        // filtrar faria a gente fugir de um shiny "errado", perdido
                        // pra sempre. Então checa todo encontro.
                        if self.check(gba, profile, target, base) == CheckResult::Shiny {
                            return CheckResult::Shiny;
                        }
                        if let Some(stop) = self.judge_species() {
                            return stop;
                        }
                        // Não serve: foge pra próxima tentativa.
                        self.enter_flee(gba);
                        continue;
                    }
                    // Overworld: injeta a seed da tentativa (uma vez) e gira.
                    if !self.seed_injected {
                        if let Some(addr) = profile.rng_addr {
                            gba.bus.write_u32(addr, self.pending_seed);
                        }
                        self.seed_injected = true;
                    }
                    if target.method == HuntMethod::Fishing {
                        if let Some(stop) = self.drive_fish(gba, profile) {
                            self.clear_inputs(gba);
                            return stop;
                        }
                    } else {
                        self.drive_spin(gba, profile);
                    }
                    gba.run_frame();
                    self.spin_frames += 1;
                }
                WildPhase::Fleeing => {
                    if !in_battle(gba, profile) {
                        // Voltou ao overworld: religa o giro na próxima direção.
                        self.resume_spin(gba);
                        continue;
                    }
                    self.drive_flee(gba, profile);
                    gba.run_frame();
                    self.flee_frames += 1;
                }
            }
        }
        CheckResult::NotReady
    }

    /// Passo da caça de **ovo** ([`HuntMethod::DaycareEgg`]): do título ao mapa
    /// com A; no mapa, anda pra lá e pra cá até o contador da creche fechar 255,
    /// quando o jogo sorteia se nasce um ovo. Nasceu ⇒ checa o PID; não nasceu ⇒
    /// reseta sem contar tentativa (andar mais 256 passos custa mais que o boot).
    fn egg_tick(
        &mut self,
        gba: &mut Gba,
        profile: &GameProfile,
        target: &TargetDef,
        batch: u32,
    ) -> CheckResult {
        let Some(dc) = profile.daycare else {
            return CheckResult::DaycareEmpty;
        };
        for _ in 0..batch {
            self.maybe_inject_seed(gba, profile);
            // Com o mapa carregado, nada de A: ele falaria com quem está em frente.
            let on_map = gba.bus.read_u32(dc.map_callback) != 0;
            if on_map {
                self.drive_walk(gba);
            } else {
                let press = self.press_a(gba, profile, target);
                gba.bus.io.joypad.set_button(Button::A, press);
            }
            gba.run_frame();
            self.frames_this_attempt += 1;
            if !on_map {
                if self.frames_this_attempt >= EGG_STUCK_FRAMES {
                    self.soft_reset(gba);
                    return CheckResult::NotReady;
                }
                continue;
            }
            self.egg.map_frames += 1;
            if self.egg.map_frames < EGG_SETTLE_FRAMES {
                continue;
            }
            let state = read_daycare(gba, &dc);
            let Some(state) = state.filter(|s| s.parents) else {
                self.clear_inputs(gba);
                return CheckResult::DaycareEmpty;
            };
            if self.egg.map_frames == EGG_SETTLE_FRAMES {
                self.egg.steps = state.steps;
                if state.egg_pid != 0 {
                    self.clear_inputs(gba);
                    return CheckResult::EggWaiting;
                }
                continue;
            }
            if state.steps != self.egg.steps {
                self.egg.steps = state.steps;
                self.egg.walked = true;
                self.egg.idle = 0;
                self.egg.dir ^= 1;
                self.egg.dir_frames = 0;
            }
            if state.egg_pid != 0 {
                self.clear_inputs(gba);
                let block2 = gba.bus.read_u32(dc.block2_ptr);
                // TID/SID direto do save: o líder do time pode ser de troca.
                let otid = u32::from(gba.bus.read_u16(block2 + 0x0A))
                    | u32::from(gba.bus.read_u16(block2 + 0x0C)) << 16;
                let result = self.judge(target, state.egg_pid, target.species, otid);
                if result != CheckResult::Shiny {
                    self.soft_reset(gba);
                }
                return result;
            }
            // O ovo nasce no mesmo frame em que o contador fecha 255; um frame de
            // folga e, sem ovo, recomeça.
            if self.egg.walked && state.steps & 0xFF == 0xFF && self.egg.idle >= 1 {
                self.soft_reset(gba);
                return CheckResult::NotReady;
            }
            if self.egg.idle >= EGG_STUCK_FRAMES {
                self.clear_inputs(gba);
                return CheckResult::CannotWalk;
            }
            self.egg.idle += 1;
        }
        CheckResult::NotReady
    }

    /// Caminhada da caça de ovo: segura a direção e o B (corre). A cada passo
    /// contado o `egg_tick` inverte a direção; sem passo, tenta a próxima e passa
    /// a **tocar** o B, que fecha a mensagem que estiver travando o personagem.
    fn drive_walk(&mut self, gba: &mut Gba) {
        if self.egg.dir_frames >= EGG_BLOCKED_FRAMES {
            self.egg.dir = (self.egg.dir + 1) % EGG_DIRS.len();
            self.egg.dir_frames = 0;
        }
        self.egg.dir_frames += 1;
        let blocked = self.egg.idle >= EGG_BLOCKED_FRAMES;
        let b = !blocked || (self.egg.idle / MASH_PERIOD).is_multiple_of(2);
        for (i, &d) in EGG_DIRS.iter().enumerate() {
            gba.bus.io.joypad.set_button(d, i == self.egg.dir);
        }
        gba.bus.io.joypad.set_button(Button::A, false);
        gba.bus.io.joypad.set_button(Button::B, b);
    }

    /// Cicla as direções (uma de cada vez) na ordem [`WILD_DIRS`], dando um **tap
    /// curto** ([`WILD_TAP_FRAMES`]) seguido de um respiro ([`WILD_GAP_FRAMES`]).
    /// O tap só **gira** o personagem (muda a direção que ele encara) sem dar o
    /// passo, então ele fica no mesmo tile da grama — e cada giro já conta pro
    /// sorteio de encontro. Dirigido por `spin_frames` (persistente). As demais
    /// direções ficam soltas.
    ///
    /// Com `player_facing` mapeado, se a vez é da direção que o personagem já
    /// encara, toca a próxima do ciclo: tocar a direção encarada dá um **passo**,
    /// e como o passo (16 frames) é múltiplo da janela do giro, os toques seguintes
    /// caem sempre no fim do passo e o mantêm andando em quadrado pela grama.
    fn drive_spin(&self, gba: &mut Gba, profile: &GameProfile) {
        let mut idx = (self.spin_frames / WILD_TURN_FRAMES) as usize % WILD_DIRS.len();
        let phase = self.spin_frames % WILD_TURN_FRAMES;
        let tapping = phase < WILD_TAP_FRAMES;
        if tapping {
            if let Some(addr) = profile.player_facing {
                let facing = gba.bus.read_u8(addr) & 0x0F;
                if facing_of(WILD_DIRS[idx]) == facing {
                    idx = (idx + 1) % WILD_DIRS.len();
                }
            }
        }
        let active = WILD_DIRS[idx];
        for b in WILD_DIRS {
            gba.bus.io.joypad.set_button(b, tapping && b == active);
        }
    }

    /// Dirige a pesca ([`HuntMethod::Fishing`]) por um frame, seguindo o passo da
    /// `Task_Fishing`:
    ///
    /// - sem a task (e sem fisgada pendente): toca SELECT pra lançar a vara;
    /// - nos "..." nada (um A ali espanta o peixe);
    /// - na mordida ([`FISH_WAIT_FOR_A`]) toca A no mesmo frame;
    /// - nos textos (fisgou / escapou / nem uma beliscada) toca A pra avançar.
    ///
    /// Fisgou ⇒ espera a batalha sem relançar (a task acaba antes da
    /// transição). `Some(CannotFish)` = a vara não abre: a caça para.
    fn drive_fish(&mut self, gba: &mut Gba, profile: &GameProfile) -> Option<CheckResult> {
        let tasks = profile.tasks?;
        let func = *self
            .fish_func
            .get_or_insert_with(|| find_fishing_task(&gba.bus.cartridge.rom, tasks));
        let Some(func) = func else {
            return Some(CheckResult::CannotFish);
        };
        let mut a = false;
        let mut select = false;
        match fishing_step(gba, tasks, func) {
            Some(step) => {
                self.fish_idle = 0;
                self.fish_misses = 0;
                if step == FISH_MON_ON_HOOK || step == FISH_MON_ON_HOOK + 1 {
                    self.fish_hooked = true;
                }
                a = match step {
                    FISH_WAIT_FOR_A => !self.fish_a_last,
                    FISH_TEXT_FIRST..=FISH_TEXT_LAST => {
                        self.spin_frames.is_multiple_of(FISH_TEXT_TAP_EVERY)
                    }
                    _ => false,
                };
            }
            None if self.fish_hooked => {
                // Fisgou: a batalha vem aí. Só desiste se ela nunca chegar.
                self.fish_idle += 1;
                if self.fish_idle > FISH_HOOK_TIMEOUT {
                    self.fish_hooked = false;
                    self.fish_idle = 0;
                }
            }
            None => {
                if self.fish_idle % FISH_CAST_RETRY == FISH_CAST_DELAY {
                    if self.fish_misses >= FISH_MAX_MISSES {
                        return Some(CheckResult::CannotFish);
                    }
                    self.fish_misses += 1;
                    select = true;
                }
                self.fish_idle += 1;
            }
        }
        self.fish_a_last = a;
        for b in WILD_ALL_BUTTONS {
            let on = (b == Button::A && a) || (b == Button::Select && select);
            gba.bus.io.joypad.set_button(b, on);
        }
        None
    }

    /// Toca a sequência de fuga ([`FLEE_INPUTS`]) em ciclo, um botão por passo de
    /// [`FLEE_STEP_FRAMES`] (tap curto + respiro). Dirigida por `flee_frames`.
    /// Com o cursor mapeado, o A só sai em CORRER (senão vira B).
    fn drive_flee(&self, gba: &mut Gba, profile: &GameProfile) {
        let idx = (self.flee_frames / FLEE_STEP_FRAMES) as usize % FLEE_INPUTS.len();
        let phase = self.flee_frames % FLEE_STEP_FRAMES;
        let pressing = phase < FLEE_TAP_FRAMES;
        let mut active = FLEE_INPUTS[idx];
        if active == Button::A {
            if let Some(addr) = profile.action_cursor {
                if gba.bus.read_u8(addr) != ACTION_RUN {
                    active = Button::B;
                }
            }
        }
        for b in WILD_ALL_BUTTONS {
            gba.bus.io.joypad.set_button(b, pressing && b == active);
        }
    }

    /// Dirige o passo de aproximação do [`HuntMethod::SoftResetApproach`]: a
    /// partir de [`APPROACH_START_FRAME`], segura a direção do lendário por
    /// [`APPROACH_HOLD_FRAMES`] e solta por [`APPROACH_GAP_FRAMES`], em ciclo,
    /// até o encontro carregar (ou a tentativa estourar o timeout).
    ///
    /// O ciclo repetir é de propósito: não sabemos em que frame exato o save
    /// termina de carregar no overworld, e uma direção segurada numa tela de menu
    /// vertical não faz nada — então tentar de novo a cada ~40 frames é mais
    /// robusto do que cravar o frame do passo. No-op nos demais métodos.
    fn drive_approach(&self, gba: &mut Gba, target: &TargetDef) {
        let HuntMethod::SoftResetApproach(dir) = target.method else {
            return;
        };
        let held = self
            .frames_this_attempt
            .checked_sub(APPROACH_START_FRAME)
            .is_some_and(|f| f % APPROACH_CYCLE_FRAMES < APPROACH_HOLD_FRAMES);
        gba.bus.io.joypad.set_button(approach_button(dir), held);
    }

    /// Solta todos os botões dirigidos pela caça (na transição entre fases, pra
    /// não vazar input).
    fn clear_inputs(&self, gba: &mut Gba) {
        for b in WILD_ALL_BUTTONS {
            gba.bus.io.joypad.set_button(b, false);
        }
    }

    /// Entra na fase de fuga: solta tudo e zera o contador da fuga.
    fn enter_flee(&mut self, gba: &mut Gba) {
        self.clear_inputs(gba);
        self.wild_phase = WildPhase::Fleeing;
        self.flee_frames = 0;
    }

    /// Volta ao overworld depois da fuga: sorteia a seed da próxima tentativa e
    /// **avança o giro pra próxima direção** do ciclo. Como o personagem termina a
    /// batalha encarando a direção em que entrou (a última tapeada), pular pra
    /// próxima garante que o 1º tap seja um giro de verdade, não um passo.
    fn resume_spin(&mut self, gba: &mut Gba) {
        self.clear_inputs(gba);
        self.wild_phase = WildPhase::Spinning;
        self.fish_hooked = false;
        self.fish_idle = 0;
        self.fish_misses = 0;
        self.fish_a_last = false;
        self.spin_frames = (self.spin_frames / WILD_TURN_FRAMES + 1) * WILD_TURN_FRAMES;
        self.reroll_seed(); // nova seed + seed_injected=false (injeta no próximo giro)
    }

    /// Uma tentativa completa (bloqueante): reset → avança → checa.
    /// Usada em testes/headless; a UI roda os passos separados pra não travar.
    pub fn try_once(
        &mut self,
        gba: &mut Gba,
        profile: &GameProfile,
        target: &TargetDef,
    ) -> CheckResult {
        // Lendário e presente estático re-rolam o PID via soft-reset; o selvagem
        // (WildSpin) não usa try_once, e o inicial parte do estado já carregado.
        if matches!(
            target.method,
            HuntMethod::SoftResetLegendary
                | HuntMethod::SoftResetApproach(_)
                | HuntMethod::StaticGift
                | HuntMethod::GameCornerPrize { .. }
        ) {
            self.soft_reset(gba);
        }
        if !self.advance_to_encounter(gba, profile, target, 60 * 60) {
            return CheckResult::NotReady;
        }
        let Some(base) = self.ready_base(gba, profile, target) else {
            return CheckResult::NotReady;
        };
        self.check(gba, profile, target, base)
    }
}

impl Default for Hunter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use games::{Slot, StarterCursor, StarterMenu, TargetDef};

    #[test]
    fn recap_is_skipped_with_a_delayed_b_tap() {
        let profile = GameProfile {
            code: "TEST",
            name: "test",
            player_party: 0x0200_0000,
            enemy_party: 0x0200_1000,
            rng_addr: None,
            starter_menu: None,
            battle_flag: None,
            action_cursor: None,
            prize_menu: None,
            coins: None,
            quest_log: Some(0x0203_1DD8),
            saved_party_count: None,
            player_facing: None,
            tasks: None,
            daycare: None,
            egg_step_counter: None,
            hatch_abilities: false,
            location: None,
            targets: &[],
        };
        let mut gba = Gba::new();
        let mut h = Hunter::new();
        let b_down = |gba: &mut Gba| gba.bus.io.joypad.keyinput() & (1 << Button::B as u16) == 0;
        // Sem retrospectiva: não interfere.
        assert!(!h.drive_recap_skip(&mut gba, &profile));
        // Retrospectiva ligou no frame 100: B solto nos primeiros frames...
        gba.bus.write_u8(0x0203_1DD8, 1);
        h.frames_this_attempt = 100;
        assert!(h.drive_recap_skip(&mut gba, &profile));
        assert!(!b_down(&mut gba));
        // ...pressionado a partir do atraso, por MASH_PERIOD frames...
        h.frames_this_attempt = 100 + RECAP_SKIP_DELAY;
        assert!(h.drive_recap_skip(&mut gba, &profile));
        assert!(b_down(&mut gba));
        h.frames_this_attempt = 100 + RECAP_SKIP_DELAY + MASH_PERIOD;
        h.drive_recap_skip(&mut gba, &profile);
        assert!(!b_down(&mut gba));
        // ...e solto quando ela termina.
        gba.bus.write_u8(0x0203_1DD8, 0);
        assert!(!h.drive_recap_skip(&mut gba, &profile));
        assert!(!b_down(&mut gba));
    }

    #[test]
    fn prize_hunt_never_taps_a_while_text_is_printing() {
        use crate::games::PrizeMenu;
        let profile = GameProfile {
            code: "TEST",
            name: "test",
            player_party: 0x0200_0000,
            enemy_party: 0x0200_1000,
            rng_addr: None,
            starter_menu: None,
            battle_flag: None,
            action_cursor: None,
            prize_menu: Some(PrizeMenu {
                cursor_addr: 0x0203_ADE6,
                max_addr: 0x0203_ADE8,
                max: 5,
                text_wait: (0x0300_222B, 3),
            }),
            coins: None,
            quest_log: None,
            saved_party_count: None,
            player_facing: None,
            tasks: None,
            daycare: None,
            egg_step_counter: None,
            hatch_abilities: false,
            location: None,
            targets: &[],
        };
        let prize = TargetDef {
            name: "Dratini (cassino)",
            species: 147,
            slot: Slot::Player,
            method: HuntMethod::GameCornerPrize {
                index: 2,
                price: 2800,
            },
            cursor: StarterCursor::Center,
        };
        let mut gba = Gba::new();
        let mut h = Hunter::new();
        let press_at = |h: &mut Hunter, gba: &mut Gba, f: u32| {
            h.frames_this_attempt = f;
            h.press_a(gba, &profile, &prize)
        };
        // Começo da tentativa: sem toque anterior, toca (título/continuar).
        assert!(press_at(&mut h, &mut gba, 0));
        // Segura o toque por MASH_PERIOD frames e depois solta.
        assert!(press_at(&mut h, &mut gba, 7));
        assert!(!press_at(&mut h, &mut gba, 8));
        // Texto escrevendo (sem espera, sem lista): não toca antes da pausa longa.
        assert!(!press_at(&mut h, &mut gba, 100));
        // Texto esperando o A: toca na hora.
        gba.bus.write_u8(0x0300_222B, 3);
        assert!(press_at(&mut h, &mut gba, 101));
        gba.bus.write_u8(0x0300_222B, 0);
        // Escrevendo de novo: nada até a pausa longa...
        assert!(!press_at(&mut h, &mut gba, 101 + PRIZE_IDLE_GAP - 1));
        // ...mas a lista de prêmios aberta libera o toque.
        gba.bus.write_u8(0x0203_ADE8, 5);
        assert!(press_at(&mut h, &mut gba, 101 + PRIZE_IDLE_GAP - 1));
    }

    #[test]
    fn prize_cursor_only_forced_on_the_prize_list_and_coins_decode() {
        use crate::games::{CoinStore, PrizeMenu};
        let profile = GameProfile {
            code: "TEST",
            name: "test",
            player_party: 0x0200_0000,
            enemy_party: 0x0200_1000,
            rng_addr: None,
            starter_menu: None,
            battle_flag: None,
            action_cursor: None,
            prize_menu: Some(PrizeMenu {
                cursor_addr: 0x0203_ADE6,
                max_addr: 0x0203_ADE8,
                max: 5,
                text_wait: (0x0300_222B, 3),
            }),
            coins: Some(CoinStore {
                block1_ptr: 0x0300_5008,
                coins_offset: 0x294,
                block2_ptr: 0x0300_500C,
                key_offset: 0xAF8,
            }),
            quest_log: None,
            saved_party_count: None,
            player_facing: None,
            tasks: None,
            daycare: None,
            egg_step_counter: None,
            hatch_abilities: false,
            location: None,
            targets: &[],
        };
        let dratini = TargetDef {
            name: "Dratini (cassino)",
            species: 147,
            slot: Slot::Player,
            method: HuntMethod::GameCornerPrize {
                index: 2,
                price: 2800,
            },
            cursor: StarterCursor::Center,
        };
        let mut gba = Gba::new();

        // SIM/NÃO (máximo 1): o cursor não é tocado.
        gba.bus.write_u8(0x0203_ADE8, 1);
        gba.bus.write_u8(0x0203_ADE6, 0);
        force_prize_cursor(&mut gba, &profile, &dratini);
        assert_eq!(gba.bus.read_u8(0x0203_ADE6), 0);

        // Lista de prêmios (máximo 5): força a posição do alvo.
        gba.bus.write_u8(0x0203_ADE8, 5);
        force_prize_cursor(&mut gba, &profile, &dratini);
        assert_eq!(gba.bus.read_u8(0x0203_ADE6), 2);

        // Moedas: sem save carregado (ponteiros fora da EWRAM) não dá pra ler.
        assert_eq!(read_coins(&mut gba, &profile), None);
        // Valores do save real do usuário: 0x75DD XOR 0x613E = 5347.
        gba.bus.write_u32(0x0300_5008, 0x0202_5554);
        gba.bus.write_u32(0x0300_500C, 0x0202_45B0);
        gba.bus.write_u16(0x0202_5554 + 0x294, 0x75DD);
        gba.bus.write_u16(0x0202_45B0 + 0xAF8, 0x613E);
        assert_eq!(read_coins(&mut gba, &profile), Some(5347));
    }

    #[test]
    fn force_starter_cursor_only_writes_when_menu_open() {
        let cursor_addr = 0x0300_5E08;
        let func_addr = cursor_addr - 8;
        let input_func = 0x0813_425D;
        let profile = GameProfile {
            code: "TEST",
            name: "test",
            player_party: 0x0200_0000,
            enemy_party: 0x0200_1000,
            rng_addr: None,
            starter_menu: Some(StarterMenu {
                cursor_addr,
                input_funcs: &[0x0813_425D],
            }),
            battle_flag: None,
            action_cursor: None,
            prize_menu: None,
            coins: None,
            quest_log: None,
            saved_party_count: None,
            player_facing: None,
            tasks: None,
            daycare: None,
            egg_step_counter: None,
            hatch_abilities: false,
            location: None,
            targets: &[],
        };
        let mudkip = TargetDef {
            name: "Mudkip",
            species: 283,
            slot: Slot::Player,
            method: HuntMethod::Starter,
            cursor: StarterCursor::Right, // valor 2
        };

        let mut gba = Gba::new();
        // Menu fechado (func != input_func): não escreve.
        gba.bus.write_u32(func_addr, 0xDEAD_BEEF);
        gba.bus.write_u8(cursor_addr, 1);
        force_starter_cursor(&mut gba, &profile, &mudkip);
        assert_eq!(
            gba.bus.read_u8(cursor_addr),
            1,
            "menu fechado não deve forçar"
        );

        // Menu aberto: força a seleção pro Poké Ball do alvo (2 = direita).
        gba.bus.write_u32(func_addr, input_func);
        force_starter_cursor(&mut gba, &profile, &mudkip);
        assert_eq!(gba.bus.read_u8(cursor_addr), 2, "deveria forçar Mudkip (2)");

        // Método não-Starter (lendário) é no-op mesmo com a func batendo.
        let legend = TargetDef {
            method: HuntMethod::SoftResetLegendary,
            ..mudkip
        };
        gba.bus.write_u8(cursor_addr, 1);
        force_starter_cursor(&mut gba, &profile, &legend);
        assert_eq!(
            gba.bus.read_u8(cursor_addr),
            1,
            "lendário não mexe no cursor"
        );
    }

    #[test]
    fn shiny_formula_known_values() {
        assert!(is_shiny_gen3(0, 0, 0));
        assert!(!is_shiny_gen3(0xABCD_1234, 0x1111, 0x2222));
    }

    /// Escreve um Pokémon Gen 3 sintético na RAM (EWRAM) pra testar a leitura.
    /// Faz o caminho inverso da descriptografia: cifra a sub-struct Growth com
    /// a espécie e calcula o checksum correto.
    fn write_synthetic_mon(gba: &mut Gba, base: u32, pid: u32, otid: u32, species: u16) {
        gba.bus.write_u32(base, pid);
        gba.bus.write_u32(base + 0x04, otid);

        let key = pid ^ otid;
        // Monta 12 palavras descriptografadas; só Growth[0] (espécie) é não-zero.
        let mut words = [0u32; 12];
        let order = SUBSTRUCT_ORDER[(pid % 24) as usize];
        let growth_slot = order.iter().position(|&t| t == 0).unwrap();
        words[growth_slot * 3] = species as u32;

        // Checksum = soma dos 24 halfwords das palavras em claro.
        let mut sum: u32 = 0;
        for w in words {
            sum = sum.wrapping_add(w & 0xFFFF).wrapping_add(w >> 16);
        }
        gba.bus.write_u16(base + 0x1C, sum as u16);

        // Grava as palavras cifradas (XOR key).
        for (i, w) in words.iter().enumerate() {
            gba.bus.write_u32(base + 0x20 + (i as u32) * 4, w ^ key);
        }
    }

    #[test]
    fn read_mon_decrypts_species_and_validates() {
        let mut gba = Gba::new();
        let base = 0x0200_0000; // EWRAM
        write_synthetic_mon(&mut gba, base, 0x1234_5678, 0xDEAD_BEEF, 384);

        let mon = read_mon(&mut gba, base);
        assert_eq!(mon.pid, 0x1234_5678);
        assert_eq!(mon.otid, 0xDEAD_BEEF);
        assert_eq!(mon.species, 384);
        assert!(mon.valid, "checksum deveria conferir");
    }

    #[test]
    fn read_mon_empty_slot_is_invalid() {
        // Slot zerado (time sem Pokémon): checksum 0 == 0 "bate", mas pid==0
        // ⇒ tem que ser inválido pra não disparar falso encontro no inicial.
        let mut gba = Gba::new();
        let mon = read_mon(&mut gba, 0x0200_0200);
        assert_eq!(mon.pid, 0);
        assert!(!mon.valid);
    }

    #[test]
    fn read_mon_flags_garbage_as_invalid() {
        let mut gba = Gba::new();
        let base = 0x0200_0100;
        // Sem escrever nada coerente: checksum não vai bater.
        gba.bus.write_u32(base, 0x1111_1111);
        gba.bus.write_u16(base + 0x1C, 0x9999);
        let mon = read_mon(&mut gba, base);
        assert!(!mon.valid);
    }

    /// As seeds de uma única instância não podem repetir em ciclo curto (o bug
    /// antigo: a fórmula `attempts % 300` repetia a cada 300 tentativas). Colhe
    /// muitas seeds e exige diversidade quase total.
    #[test]
    fn lcg_reachable_tells_advance_from_reseed() {
        let s = 0x1234_5678;
        let mut t = s;
        for _ in 0..50 {
            t = lcg_next(t);
        }
        assert!(lcg_reachable(s, s, 4096), "0 passos = mesmo valor");
        assert!(
            lcg_reachable(s, t, 4096),
            "50 passos do LCG = avanço normal"
        );
        assert!(!lcg_reachable(s, 0x0000_ABCD, 4096), "valor novo = re-seed");
    }

    /// Regressão FRLG: o jogo re-semeia o RNG (Timer1) ao sair do título, DEPOIS
    /// da injeção do frame 200 — antes o Hunter não percebia e todo reset dava o
    /// mesmo PID. Agora um re-seed depois da injeção dispara uma reinjeção; um
    /// avanço normal do LCG não.
    #[test]
    fn reinjects_seed_when_game_reseeds_after_injection() {
        let rng = 0x0300_5000;
        let mut gba = Gba::new();
        let profile = GameProfile {
            code: "TEST",
            name: "test",
            player_party: 0x0200_0000,
            enemy_party: 0x0200_1000,
            rng_addr: Some(rng),
            starter_menu: None,
            battle_flag: None,
            action_cursor: None,
            prize_menu: None,
            coins: None,
            quest_log: None,
            saved_party_count: None,
            player_facing: None,
            tasks: None,
            daycare: None,
            egg_step_counter: None,
            hatch_abilities: false,
            location: None,
            targets: &[],
        };
        let mut h = Hunter::new();

        // Antes do frame de injeção: não mexe no RNG.
        h.frames_this_attempt = SEED_INJECT_FRAME - 1;
        gba.bus.write_u32(rng, 0x0000_0042);
        h.maybe_inject_seed(&mut gba, &profile);
        assert_eq!(gba.bus.read_u32(rng), 0x0000_0042);

        // No frame de injeção: escreve a seed da tentativa.
        h.frames_this_attempt = SEED_INJECT_FRAME;
        h.maybe_inject_seed(&mut gba, &profile);
        let injected = gba.bus.read_u32(rng);
        assert_eq!(injected, h.pending_seed);

        // O jogo avança o RNG normalmente: nada muda.
        let advanced = lcg_next(lcg_next(injected));
        gba.bus.write_u32(rng, advanced);
        h.maybe_inject_seed(&mut gba, &profile);
        assert_eq!(gba.bus.read_u32(rng), advanced);

        // O jogo re-semeia com um valor de 16 bits (Timer1): reinjeta seed nova.
        gba.bus.write_u32(rng, 0x0000_0A6A);
        h.maybe_inject_seed(&mut gba, &profile);
        let reinjected = gba.bus.read_u32(rng);
        assert_ne!(
            reinjected, 0x0000_0A6A,
            "re-seed do jogo deveria ser sobrescrito"
        );
    }

    #[test]
    fn species_hunt_stops_at_the_target_or_in_the_wrong_spot() {
        use wild::{Habitat, SpeciesGoal, WildMon};
        let mon = |species| WildMon {
            habitat: Habitat::Land,
            species,
            chance: 50,
            min_level: 5,
            max_level: 5,
        };
        let goal = SpeciesGoal::new(mon(10), &[mon(10), mon(11)]);
        let mut h = Hunter::for_species(goal);
        let see = |h: &mut Hunter, species| {
            h.last_species = species;
            h.judge_species()
        };
        // Vizinho da lista não para nada, e zera a conta dos estranhos.
        for _ in 0..3 {
            for _ in 0..MAX_STRANGERS - 1 {
                assert_eq!(see(&mut h, 99), None);
            }
            assert_eq!(see(&mut h, 11), None);
        }
        for _ in 0..MAX_STRANGERS - 1 {
            assert_eq!(see(&mut h, 99), None);
        }
        assert_eq!(see(&mut h, 99), Some(CheckResult::WrongSpot));
        assert!(!h.found);

        assert_eq!(see(&mut h, 10), Some(CheckResult::Found));
        assert!(h.found && !h.found_shiny());
        h.attempts = 2;
        assert!((h.cumulative_chance() - 0.75).abs() < 1e-9);

        // Caça de shiny: a espécie não decide nada.
        assert_eq!(see(&mut Hunter::new(), 10), None);
    }

    #[test]
    fn seeds_do_not_cycle() {
        let mut h = Hunter::new();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..5000 {
            h.reroll_seed();
            seen.insert(h.pending_seed);
        }
        // PRNG de 32 bits: 5000 sorteios quase não colidem (aniversário ~0.3%).
        assert!(
            seen.len() > 4990,
            "seeds pouco diversas ({} únicas) — voltou a repetir em ciclo?",
            seen.len()
        );
    }

    /// Duas instâncias criadas separadamente não podem produzir a mesma
    /// sequência de seeds (o bug antigo: 4 emuladores idênticos explorando os
    /// mesmos PIDs).
    /// Regressão (CI Windows): seeds pedidas em sequência no mesmo processo nunca
    /// podem coincidir, mesmo que o relógio não tenha andado entre elas.
    #[test]
    fn host_seeds_differ_back_to_back() {
        let seeds: std::collections::HashSet<u64> =
            (0..1000).map(|_| Hunter::host_seed()).collect();
        assert_eq!(seeds.len(), 1000, "host_seed repetiu dentro do processo");
    }

    #[test]
    fn instances_diverge() {
        let (mut a, mut b) = (Hunter::new(), Hunter::new());
        let seq = |h: &mut Hunter| {
            (0..50)
                .map(|_| {
                    h.reroll_seed();
                    h.pending_seed
                })
                .collect::<Vec<_>>()
        };
        assert_ne!(
            seq(&mut a),
            seq(&mut b),
            "instâncias geraram a MESMA sequência"
        );
    }

    /// `best_shiny_value`/`best_attempt` guardam o menor valor já visto e quando.
    #[test]
    fn tracks_closest_shiny_value() {
        let mut gba = Gba::new();
        let profile = GameProfile {
            code: "TEST",
            name: "test",
            player_party: 0x0200_0000,
            enemy_party: 0x0200_1000,
            rng_addr: None,
            starter_menu: None,
            battle_flag: None,
            action_cursor: None,
            prize_menu: None,
            coins: None,
            quest_log: None,
            saved_party_count: None,
            player_facing: None,
            tasks: None,
            daycare: None,
            egg_step_counter: None,
            hatch_abilities: false,
            location: None,
            targets: &[],
        };
        let target = TargetDef {
            name: "alvo",
            species: 0,
            slot: Slot::Enemy,
            method: HuntMethod::SoftResetLegendary,
            cursor: StarterCursor::Center,
        };
        let otid = 0x2222_1111; // TID=0x1111, SID=0x2222 → TID^SID = 0x3333
        write_synthetic_mon(&mut gba, profile.player_party, 0xAAAA_BBBB, otid, 1);

        let mut hunter = Hunter::new();
        // PIDs escolhidos pra dar shiny_value 50, depois 20, depois 80.
        for (pid, expected_sv) in [
            (0x0000_3301u32, 50u16),
            (0x0000_3327, 20),
            (0x0000_3363, 80),
        ] {
            write_synthetic_mon(&mut gba, profile.enemy_party, pid, otid, 100);
            hunter.check(&mut gba, &profile, &target, profile.enemy_party);
            assert_eq!(hunter.last_shiny_value, expected_sv);
        }
        // O recorde é o menor (20), fixado na 2ª tentativa.
        assert_eq!(hunter.best_shiny_value, 20);
        assert_eq!(hunter.best_attempt, 2);
    }

    #[test]
    fn check_detects_shiny_from_player_ids() {
        let mut gba = Gba::new();
        // Perfil sintético apontando pra dois cantos da EWRAM.
        let profile = GameProfile {
            code: "TEST",
            name: "test",
            player_party: 0x0200_0000,
            enemy_party: 0x0200_1000,
            rng_addr: None,
            starter_menu: None,
            battle_flag: None,
            action_cursor: None,
            prize_menu: None,
            coins: None,
            quest_log: None,
            saved_party_count: None,
            player_facing: None,
            tasks: None,
            daycare: None,
            egg_step_counter: None,
            hatch_abilities: false,
            location: None,
            targets: &[],
        };
        let target = TargetDef {
            name: "alvo",
            species: 0,
            slot: Slot::Enemy,
            method: HuntMethod::SoftResetLegendary,
            cursor: StarterCursor::Center,
        };

        // Jogador com TID=0x1111, SID=0x2222 (OTID = SID<<16 | TID).
        let otid = 0x2222_1111;
        write_synthetic_mon(&mut gba, profile.player_party, 0xAAAA_BBBB, otid, 1);

        // PID do alvo escolhido pra dar shiny: (PIDhi^PIDlo^TID^SID) < 8.
        // Com TID^SID = 0x1111^0x2222 = 0x3333, escolho PID tal que
        // PIDhi^PIDlo == 0x3333 → resultado 0 (shiny).
        let pid = 0x0000_3333; // hi=0x0000, lo=0x3333 → 0x3333
        write_synthetic_mon(&mut gba, profile.enemy_party, pid, otid, 100);

        let mut hunter = Hunter::new();
        assert_eq!(
            hunter.check(&mut gba, &profile, &target, profile.enemy_party),
            CheckResult::Shiny
        );
        assert!(hunter.found);
        assert_eq!(hunter.last_pid, pid);

        // Um PID claramente não-shiny.
        write_synthetic_mon(&mut gba, profile.enemy_party, 0x1234_5678, otid, 100);
        let mut hunter2 = Hunter::new();
        assert_eq!(
            hunter2.check(&mut gba, &profile, &target, profile.enemy_party),
            CheckResult::NotShiny
        );
    }

    /// [`find_new_party_mon`] acha a espécie em qualquer slot que estava LIVRE
    /// no baseline (o presente cai no 1º slot livre, não no 0) e ignora os que já
    /// estavam ocupados — mesmo que sejam da espécie-alvo.
    #[test]
    fn find_new_party_mon_only_looks_at_slots_free_in_baseline() {
        let mut gba = Gba::new();
        let party = 0x0200_0000;
        // slot 0 = líder (espécie 1); slot 1 = Beldum que o jogador JÁ tinha.
        write_synthetic_mon(&mut gba, party, 0xAAAA_0001, 0x2222_1111, 1);
        let slot1 = party + PARTY_SLOT_SIZE;
        write_synthetic_mon(&mut gba, slot1, 0xBBBB_0002, 0x2222_1111, 398);
        let baseline = party_occupancy(&mut gba, party);
        assert_eq!(baseline, [true, true, false, false, false, false]);

        // O Beldum antigo não conta como presente.
        assert_eq!(find_new_party_mon(&mut gba, party, 398, &baseline), None);
        // O presente cai no slot 2 (1º livre) → achado.
        let slot2 = party + 2 * PARTY_SLOT_SIZE;
        write_synthetic_mon(&mut gba, slot2, 0xCCCC_0003, 0x2222_1111, 398);
        assert_eq!(
            find_new_party_mon(&mut gba, party, 398, &baseline),
            Some(slot2)
        );
        // Espécie ausente → None.
        assert_eq!(find_new_party_mon(&mut gba, party, 999, &baseline), None);
    }

    /// Presente estático com o time cheio: o `observe_gift_party` acusa
    /// `PartyFull` (o presente iria pro PC e a caça nunca o veria); com um slot
    /// livre, grava o baseline e segue.
    #[test]
    fn static_gift_with_full_party_reports_party_full() {
        let mut gba = Gba::new();
        let profile = GameProfile {
            code: "TEST",
            name: "test",
            player_party: 0x0200_0000,
            enemy_party: 0x0200_1000,
            rng_addr: None,
            starter_menu: None,
            battle_flag: None,
            action_cursor: None,
            prize_menu: None,
            coins: None,
            quest_log: None,
            saved_party_count: None,
            player_facing: None,
            tasks: None,
            daycare: None,
            egg_step_counter: None,
            hatch_abilities: false,
            location: None,
            targets: &[],
        };
        let target = TargetDef {
            name: "Beldum",
            species: 398,
            slot: Slot::Player,
            method: HuntMethod::StaticGift,
            cursor: StarterCursor::Center,
        };
        let mut hunter = Hunter::new();
        // Time ainda não carregou (título): nada a dizer.
        assert_eq!(hunter.observe_gift_party(&mut gba, &profile, &target), None);
        assert!(hunter.gift_baseline.is_none());

        for i in 0..5 {
            let base = profile.player_party + i * PARTY_SLOT_SIZE;
            write_synthetic_mon(&mut gba, base, 0x1000 + i, 0x2222_1111, 1);
        }
        // 5 de 6: grava o baseline e segue.
        assert_eq!(hunter.observe_gift_party(&mut gba, &profile, &target), None);
        assert_eq!(
            hunter.gift_baseline,
            Some([true, true, true, true, true, false])
        );

        // Time cheio (caça nova): PartyFull.
        let mut hunter = Hunter::new();
        let base = profile.player_party + 5 * PARTY_SLOT_SIZE;
        write_synthetic_mon(&mut gba, base, 0x1005, 0x2222_1111, 1);
        assert_eq!(
            hunter.observe_gift_party(&mut gba, &profile, &target),
            Some(CheckResult::PartyFull)
        );
    }

    /// Inicial do FR/LG: o save tem o time VAZIO, então o 1º Pokémon a aparecer
    /// no `gPlayerParty` já é o presente. O baseline vem do tamanho do time no
    /// save (0), não da RAM — senão o inicial contava como "já estava aí", a
    /// caça nunca o achava e o A-mash ia parar na tela de apelido.
    #[test]
    fn static_gift_with_empty_saved_party_finds_the_starter() {
        let mut gba = Gba::new();
        let block1 = 0x0201_0000;
        let profile = GameProfile {
            code: "TEST",
            name: "test",
            player_party: 0x0200_0000,
            enemy_party: 0x0200_1000,
            rng_addr: None,
            starter_menu: None,
            battle_flag: None,
            action_cursor: None,
            prize_menu: None,
            coins: None,
            quest_log: None,
            saved_party_count: Some(SaveAddr::Ptr(0x0300_0100, 0x34)),
            player_facing: None,
            tasks: None,
            daycare: None,
            egg_step_counter: None,
            hatch_abilities: false,
            location: None,
            targets: &[],
        };
        let target = TargetDef {
            name: "Bulbasaur (inicial)",
            species: 1,
            slot: Slot::Player,
            method: HuntMethod::StaticGift,
            cursor: StarterCursor::Center,
        };
        gba.bus.write_u32(0x0300_0100, block1);
        gba.bus.write_u8(block1 + 0x34, 0);
        let mut hunter = Hunter::new();
        // Time vazio na RAM: espera.
        assert_eq!(hunter.observe_gift_party(&mut gba, &profile, &target), None);
        assert!(hunter.ready_base(&mut gba, &profile, &target).is_none());

        // O inicial chega no slot 0.
        write_synthetic_mon(&mut gba, profile.player_party, 0xAAAA_0001, 0x2222_1111, 1);
        assert_eq!(hunter.observe_gift_party(&mut gba, &profile, &target), None);
        assert_eq!(hunter.gift_baseline, Some([false; 6]));
        assert_eq!(
            hunter.ready_base(&mut gba, &profile, &target),
            Some(profile.player_party)
        );
    }

    /// O [`HuntMethod::StaticGift`] só fica "pronto" quando o presente aparece num
    /// slot do time; `ready_base` resolve esse slot e `check` lê o PID de lá usando
    /// o TID/SID do líder (slot 0).
    #[test]
    fn static_gift_resolves_party_slot_and_checks_shiny() {
        let mut gba = Gba::new();
        let profile = GameProfile {
            code: "TEST",
            name: "test",
            player_party: 0x0200_0000,
            enemy_party: 0x0200_1000,
            rng_addr: None,
            starter_menu: None,
            battle_flag: None,
            action_cursor: None,
            prize_menu: None,
            coins: None,
            quest_log: None,
            saved_party_count: None,
            player_facing: None,
            tasks: None,
            daycare: None,
            egg_step_counter: None,
            hatch_abilities: false,
            location: None,
            targets: &[],
        };
        let target = TargetDef {
            name: "Beldum",
            species: 398,
            slot: Slot::Player,
            method: HuntMethod::StaticGift,
            cursor: StarterCursor::Center,
        };

        // Líder do time (slot 0) dá o TID/SID do jogador (TID^SID = 0x3333).
        let otid = 0x2222_1111;
        write_synthetic_mon(&mut gba, profile.player_party, 0xAAAA_BBBB, otid, 1);

        let mut hunter = Hunter::new();
        // Time carregou com só o líder: o baseline grava o slot 0 ocupado.
        assert_eq!(hunter.observe_gift_party(&mut gba, &profile, &target), None);
        // Sem o presente ainda: encontro não está pronto.
        assert_eq!(hunter.ready_base(&mut gba, &profile, &target), None);

        // Presente shiny cai no slot 1: PIDhi^PIDlo = 0x3333 → valor 0 (< 8).
        let gift_base = profile.player_party + PARTY_SLOT_SIZE;
        write_synthetic_mon(&mut gba, gift_base, 0x0000_3333, otid, 398);

        assert_eq!(
            hunter.ready_base(&mut gba, &profile, &target),
            Some(gift_base)
        );
        assert_eq!(
            hunter.check(&mut gba, &profile, &target, gift_base),
            CheckResult::Shiny
        );
        assert_eq!(hunter.last_species, 398);
    }

    /// O passo de aproximação ([`HuntMethod::SoftResetApproach`]): fica solto
    /// enquanto o jogo ainda está no título (antes de [`APPROACH_START_FRAME`]),
    /// e daí em diante alterna segurado/solto em ciclo — segurado o bastante pra
    /// virar passo, não só giro.
    #[test]
    fn approach_holds_direction_in_cycles_after_boot() {
        let mut gba = Gba::new();
        let mut h = Hunter::new();
        let target = TargetDef {
            name: "Groudon",
            species: 405,
            slot: Slot::Enemy,
            method: HuntMethod::SoftResetApproach(Approach::Right),
            cursor: StarterCursor::Center,
        };
        let pressed =
            |gba: &Gba, b: Button| (gba.bus.io.joypad.keyinput() & (1 << (b as u16))) == 0;

        // Antes da janela de aproximação: nada de D-pad (o jogo ainda está no
        // título/menu de arquivo).
        h.frames_this_attempt = APPROACH_START_FRAME - 1;
        h.drive_approach(&mut gba, &target);
        assert!(
            !pressed(&gba, Button::Right),
            "cedo demais: deveria ir solto"
        );

        // Dois ciclos: segurado durante o HOLD, solto durante o GAP.
        for cycle in 0..2 {
            let base = APPROACH_START_FRAME + cycle * APPROACH_CYCLE_FRAMES;
            for f in [base, base + APPROACH_HOLD_FRAMES - 1] {
                h.frames_this_attempt = f;
                h.drive_approach(&mut gba, &target);
                assert!(
                    pressed(&gba, Button::Right),
                    "frame {f}: deveria estar segurado"
                );
            }
            for f in [
                base + APPROACH_HOLD_FRAMES,
                base + APPROACH_CYCLE_FRAMES - 1,
            ] {
                h.frames_this_attempt = f;
                h.drive_approach(&mut gba, &target);
                assert!(
                    !pressed(&gba, Button::Right),
                    "frame {f}: deveria estar solto"
                );
            }
        }

        // O passo é segurado o bastante pra virar E andar (o `WildSpin` usa tap
        // curto justamente pra NÃO andar) — se isso cair pro nível do tap, o
        // personagem só gira e a batalha nunca dispara.
        const { assert!(APPROACH_HOLD_FRAMES > WILD_TAP_FRAMES) };

        // Kyogre anda pro lado oposto.
        let kyogre = TargetDef {
            name: "Kyogre",
            species: 404,
            method: HuntMethod::SoftResetApproach(Approach::Left),
            ..target
        };
        h.frames_this_attempt = APPROACH_START_FRAME;
        h.clear_inputs(&mut gba);
        h.drive_approach(&mut gba, &kyogre);
        assert!(pressed(&gba, Button::Left));
        assert!(!pressed(&gba, Button::Right));
    }

    /// Alvos de outros métodos não podem receber D-pad do `drive_approach` — o
    /// lendário estático clássico (Regis/Rayquaza) esperaria um A parado, e andar
    /// tiraria o personagem de frente dele.
    #[test]
    fn approach_is_noop_for_other_methods() {
        let mut gba = Gba::new();
        let mut h = Hunter::new();
        let target = TargetDef {
            name: "Rayquaza",
            species: 406,
            slot: Slot::Enemy,
            method: HuntMethod::SoftResetLegendary,
            cursor: StarterCursor::Center,
        };
        h.frames_this_attempt = APPROACH_START_FRAME + 1;
        h.drive_approach(&mut gba, &target);
        for b in WILD_DIRS {
            assert!(
                (gba.bus.io.joypad.keyinput() & (1 << (b as u16))) != 0,
                "{b:?} deveria seguir solto"
            );
        }
    }

    /// O ciclo de direções do [`HuntMethod::WildSpin`]: em cada janela exatamente
    /// UMA direção (na ordem ►/▲/◄/▼) fica pressionada na fase de **tap**, e no
    /// **respiro** todas ficam soltas (tap curto ⇒ só gira, não anda). Após as 4,
    /// o ciclo reinicia na direita.
    #[test]
    fn wild_drive_spin_cycles_one_direction_per_turn() {
        let mut gba = Gba::new();
        let mut h = Hunter::new();
        let profile = GameProfile {
            player_facing: None,
            tasks: None,
            daycare: None,
            egg_step_counter: None,
            hatch_abilities: false,
            ..*games::detect("BPEE").unwrap()
        };
        let pressed =
            |gba: &Gba, b: Button| (gba.bus.io.joypad.keyinput() & (1 << (b as u16))) == 0;

        for (turn, &dir) in WILD_DIRS.iter().enumerate() {
            // Início da janela (tap): só `dir` pressionada.
            h.spin_frames = turn as u32 * WILD_TURN_FRAMES;
            h.drive_spin(&mut gba, &profile);
            for b in WILD_DIRS {
                assert_eq!(
                    pressed(&gba, b),
                    b == dir,
                    "giro {turn} (tap): {b:?} deveria estar {}",
                    if b == dir { "pressionado" } else { "solto" }
                );
            }

            // Respiro: D-pad todo solto.
            h.spin_frames = turn as u32 * WILD_TURN_FRAMES + WILD_TAP_FRAMES;
            h.drive_spin(&mut gba, &profile);
            for b in WILD_DIRS {
                assert!(
                    !pressed(&gba, b),
                    "giro {turn} (respiro): {b:?} deveria estar solto"
                );
            }
        }

        // 5ª janela → volta pra direita (ciclo reinicia).
        h.spin_frames = WILD_DIRS.len() as u32 * WILD_TURN_FRAMES;
        h.drive_spin(&mut gba, &profile);
        assert!(
            pressed(&gba, Button::Right),
            "o ciclo deveria reiniciar na direita"
        );
    }

    /// `resume_spin` avança o giro pra PRÓXIMA direção do ciclo — garante que o 1º
    /// tap pós-batalha gire (≠ a direção encarada no fim da luta) em vez de andar.
    #[test]
    fn wild_resume_spin_advances_to_next_direction() {
        let mut gba = Gba::new();
        let mut h = Hunter::new();
        let profile = GameProfile {
            player_facing: None,
            tasks: None,
            daycare: None,
            egg_step_counter: None,
            hatch_abilities: false,
            ..*games::detect("BPEE").unwrap()
        };
        let pressed =
            |gba: &Gba, b: Button| (gba.bus.io.joypad.keyinput() & (1 << (b as u16))) == 0;

        // Entrou em batalha no meio da janela da 1ª direção (►, idx 0).
        h.spin_frames = WILD_TURN_FRAMES / 2;
        h.resume_spin(&mut gba);
        // Avançou pro início da janela da 2ª direção (▲, idx 1).
        assert_eq!(h.spin_frames, WILD_TURN_FRAMES);
        assert_eq!(h.wild_phase, WildPhase::Spinning);
        h.drive_spin(&mut gba, &profile);
        assert!(pressed(&gba, Button::Up), "1º tap pós-fuga deveria ser ▲");
        assert!(
            !pressed(&gba, Button::Right),
            "não deveria repetir a direção encarada (►)"
        );
    }

    /// Com `player_facing` mapeado, o giro nunca toca a direção que o personagem
    /// já encara (esse toque vira passo e ele sai andando em quadrado): pula pra
    /// próxima do ciclo. Repro do bug: fuga terminava encarando ▲ e o 1º toque
    /// pós-fuga era ▲.
    #[test]
    fn wild_drive_spin_skips_the_facing_direction() {
        let mut gba = Gba::new();
        let mut h = Hunter::new();
        let profile = *games::detect("BPEE").unwrap();
        let addr = profile.player_facing.expect("Emerald tem player_facing");
        let pressed =
            |gba: &Gba, b: Button| (gba.bus.io.joypad.keyinput() & (1 << (b as u16))) == 0;

        for (turn, &dir) in WILD_DIRS.iter().enumerate() {
            let next = WILD_DIRS[(turn + 1) % WILD_DIRS.len()];
            h.spin_frames = turn as u32 * WILD_TURN_FRAMES;

            // Encarando a direção da vez (nibble alto = movementDirection, ignorado).
            gba.bus.write_u8(addr, 0x10 | facing_of(dir));
            h.drive_spin(&mut gba, &profile);
            assert!(
                !pressed(&gba, dir),
                "giro {turn}: tocou a direção encarada {dir:?}"
            );
            assert!(pressed(&gba, next), "giro {turn}: deveria tocar {next:?}");

            // Encarando outra direção: segue o ciclo normal.
            gba.bus.write_u8(addr, facing_of(next) * 0x11);
            h.drive_spin(&mut gba, &profile);
            assert!(pressed(&gba, dir), "giro {turn}: deveria tocar {dir:?}");
        }
    }

    /// ROM sintética com a `Task_Fishing` em `0x1000` (com um `bl` qualquer) e o
    /// literal pool apontando pro `gTasks` do Emerald.
    fn fishing_rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x2000];
        rom[0x1000..0x1030].copy_from_slice(&FISHING_TASK_CODE);
        rom[0x101E..0x1022].copy_from_slice(&[0x5A, 0xF2, 0xF9, 0xFB]);
        rom[0x1030..0x1034].copy_from_slice(&0x0849_755Cu32.to_le_bytes());
        rom[0x1034..0x1038].copy_from_slice(&0x0300_5E00u32.to_le_bytes());
        rom
    }

    #[test]
    fn finds_fishing_task_only_with_the_games_gtasks() {
        let rom = fishing_rom();
        assert_eq!(find_fishing_task(&rom, 0x0300_5E00), Some(0x0800_1001));
        // Mesmo código com o gTasks de outro jogo no pool: não é a task.
        assert_eq!(find_fishing_task(&rom, 0x0300_5090), None);
        // Um byte do código (fora do `bl`) diferente: não casa.
        let mut other = rom.clone();
        other[0x1002] ^= 0xFF;
        assert_eq!(find_fishing_task(&other, 0x0300_5E00), None);
    }

    #[test]
    fn drive_fish_follows_the_fishing_task() {
        let mut gba = Gba::new();
        gba.load_rom(fishing_rom());
        let profile = *games::detect("BPEE").unwrap();
        let tasks = profile.tasks.unwrap();
        let pressed =
            |gba: &Gba, b: Button| (gba.bus.io.joypad.keyinput() & (1 << (b as u16))) == 0;
        let set_task = |gba: &mut Gba, step: Option<u16>| {
            // Task 3 (as outras ficam inativas).
            let t = tasks + 3 * TASK_SIZE;
            gba.bus.write_u32(t, 0x0800_1001);
            gba.bus.write_u8(t + 4, step.is_some() as u8);
            gba.bus.write_u16(t + 8, step.unwrap_or(0));
        };
        let mut h = Hunter::new();
        let step = |h: &mut Hunter, gba: &mut Gba| {
            let r = h.drive_fish(gba, &profile);
            h.spin_frames += 1;
            r
        };

        // Sem a task: lança a vara (SELECT) uma vez, depois da folga.
        set_task(&mut gba, None);
        let mut selects = 0;
        for _ in 0..FISH_CAST_RETRY {
            assert_eq!(step(&mut h, &mut gba), None);
            selects += pressed(&gba, Button::Select) as u32;
            assert!(
                !pressed(&gba, Button::A),
                "A no overworld (de frente pra água = Surf)"
            );
        }
        assert_eq!(selects, 1);

        // "...": nada apertado (um A espantaria o peixe).
        set_task(&mut gba, Some(4));
        for _ in 0..30 {
            step(&mut h, &mut gba);
            assert!(!pressed(&gba, Button::A) && !pressed(&gba, Button::Select));
        }

        // Mordida: A no mesmo frame, e solto no seguinte (borda).
        set_task(&mut gba, Some(FISH_WAIT_FOR_A));
        step(&mut h, &mut gba);
        assert!(pressed(&gba, Button::A));
        step(&mut h, &mut gba);
        assert!(!pressed(&gba, Button::A));

        // Fisgou: a task some antes da batalha — não relança a vara.
        set_task(&mut gba, Some(FISH_MON_ON_HOOK));
        step(&mut h, &mut gba);
        set_task(&mut gba, None);
        for _ in 0..FISH_HOOK_TIMEOUT {
            assert_eq!(step(&mut h, &mut gba), None);
            assert!(
                !pressed(&gba, Button::Select),
                "relançou durante a transição"
            );
        }
    }

    #[test]
    fn drive_fish_gives_up_when_select_does_not_cast() {
        let mut gba = Gba::new();
        gba.load_rom(fishing_rom());
        let profile = *games::detect("BPEE").unwrap();
        let mut h = Hunter::new();
        let mut result = None;
        for _ in 0..FISH_CAST_RETRY * (FISH_MAX_MISSES + 1) {
            result = h.drive_fish(&mut gba, &profile);
            if result.is_some() {
                break;
            }
        }
        assert_eq!(result, Some(CheckResult::CannotFish));

        // Sem a Task_Fishing na ROM: para na hora.
        let mut gba = Gba::new();
        gba.load_rom(vec![0u8; 0x2000]);
        let mut h = Hunter::new();
        assert_eq!(
            h.drive_fish(&mut gba, &profile),
            Some(CheckResult::CannotFish)
        );
    }

    #[test]
    fn egg_counter_hides_glitches_and_shows_the_hatch() {
        let mut c = EggCounter::default();
        assert_eq!(c.push(None), None);
        // Ilegível por um instante, no meio do desconto: segura o valor.
        assert_eq!(c.push(Some(257)), Some(257));
        assert_eq!(c.push(None), Some(257));
        assert_eq!(c.push(Some(512)), Some(257), "255 antes do desconto");
        assert_eq!(c.push(Some(256)), Some(256), "último desconto, não chocou");
        assert_eq!(c.push(Some(3)), Some(3));
        // Chocando (o fast-forward pode pular o 1), e continua durante a cena.
        assert_eq!(c.push(Some(256)), Some(0));
        assert_eq!(c.push(Some(256)), Some(0));
        // O ovo virou Pokémon: some depois de algumas leituras.
        for _ in 1..EGG_GONE_READS {
            assert_eq!(c.push(None), Some(0));
        }
        assert_eq!(c.push(None), None);
    }

    /// Como o [`write_synthetic_mon`], mas um ovo com `cycles` ciclos.
    fn write_synthetic_egg(gba: &mut Gba, base: u32, pid: u32, otid: u32, cycles: u8) {
        write_synthetic_mon(gba, base, pid, otid, 183);
        let key = pid ^ otid;
        let order = SUBSTRUCT_ORDER[(pid % 24) as usize];
        let at = |t: u8| base + 0x20 + order.iter().position(|&x| x == t).unwrap() as u32 * 12;
        let (growth, misc) = (u32::from(cycles) << 8, 1u32 << 30);
        gba.bus.write_u32(at(0) + 8, growth ^ key);
        gba.bus.write_u32(at(3) + 4, misc ^ key);
        let sum = 183 + (growth & 0xFFFF) + (misc >> 16);
        gba.bus.write_u16(base + 0x1C, sum as u16);
    }

    #[test]
    fn egg_steps_counts_down_to_the_hatch() {
        let mut gba = Gba::new();
        let p = *games::detect("BPEE").unwrap();
        let block1 = 0x0202_5A00;
        let slot = |i: u32| p.player_party + i * PARTY_SLOT_SIZE;
        // Sem save carregado, e depois sem ovo no time.
        assert_eq!(egg_steps(&mut gba, &p), None);
        gba.bus.write_u32(0x0300_5D8C, block1);
        write_synthetic_mon(&mut gba, slot(0), 0xAAAA_0001, 0x2222_1111, 334);
        assert_eq!(egg_steps(&mut gba, &p), None);

        // Save real do usuário: contador 2, 10 ciclos.
        write_synthetic_egg(&mut gba, slot(1), 0xF8FA_B2B0, 0x1A5B_5015, 10);
        gba.bus.write_u8(block1 + 0x314C, 2);
        assert_eq!(egg_steps(&mut gba, &p), Some(2813));
        // Na virada: 254 → falta 1 passo pro desconto; em 255 falta uma volta.
        gba.bus.write_u8(block1 + 0x314C, 254);
        assert_eq!(egg_steps(&mut gba, &p), Some(1 + 2560));
        gba.bus.write_u8(block1 + 0x314C, 255);
        assert_eq!(egg_steps(&mut gba, &p), Some(256 + 2560));
        // Dois ovos: vale o mais perto.
        write_synthetic_egg(&mut gba, slot(2), 0xF8FA_B2B1, 0x1A5B_5015, 3);
        assert_eq!(egg_steps(&mut gba, &p), Some(256 + 768));
        // Magmar no time: 3 ciclos viram 2 descontos, mas só no Emerald.
        write_synthetic_mon(&mut gba, slot(3), 0xAAAA_0002, 0x2222_1111, 126);
        assert_eq!(egg_steps(&mut gba, &p), Some(256 + 512));
        let slow = GameProfile {
            hatch_abilities: false,
            ..p
        };
        assert_eq!(egg_steps(&mut gba, &slow), Some(256 + 768));
    }

    /// Creche sintética no layout do Emerald; devolve o endereço dela.
    fn setup_daycare(gba: &mut Gba, profile: &GameProfile, parents: u32) -> u32 {
        let dc = profile.daycare.unwrap();
        let (block1, block2) = (0x0202_5A00, 0x0202_4A54);
        gba.bus.write_u32(dc.block1_ptr, block1);
        gba.bus.write_u32(dc.block2_ptr, block2);
        gba.bus.write_u16(block2 + 0x0A, 0x1111);
        gba.bus.write_u16(block2 + 0x0C, 0x2222);
        let base = block1 + dc.offset;
        for i in 0..parents {
            let parent = base + i * DAYCARE_MON_SIZE;
            write_synthetic_mon(gba, parent, 0x1000 + i, 0x2222_1111, 132);
        }
        gba.bus.write_u32(dc.map_callback, 0x0808_5E05);
        base
    }

    fn egg_hunt() -> (Gba, GameProfile, TargetDef, Hunter) {
        let mut gba = Gba::new();
        gba.load_rom(vec![0u8; 0x2000]);
        let profile = *games::detect("BPEE").unwrap();
        let find = |t: &&TargetDef| t.method == HuntMethod::DaycareEgg;
        let target = *profile.targets.iter().find(find).unwrap();
        (gba, profile, target, Hunter::new())
    }

    /// Ovo já esperando, ou creche sem os dois pais: para e avisa.
    #[test]
    fn egg_hunt_stops_when_the_daycare_is_not_ready() {
        for (parents, egg, want) in [
            (2, 0x2FB3_63DA, CheckResult::EggWaiting),
            (1, 0, CheckResult::DaycareEmpty),
            (0, 0, CheckResult::DaycareEmpty),
        ] {
            let (mut gba, p, t, mut h) = egg_hunt();
            let base = setup_daycare(&mut gba, &p, parents);
            gba.bus.write_u32(base + DAYCARE_EGG_PID, egg);
            let r = h.tick(&mut gba, &p, &t, EGG_SETTLE_FRAMES, 3600);
            assert_eq!(r, want, "{parents} pais, ovo {egg:08X}");
            assert_eq!(h.attempts, 0);
        }
    }

    /// O ovo que nasce é julgado pelo TID/SID do save, não pelo líder do time.
    #[test]
    fn egg_hunt_judges_the_new_egg_with_the_save_ids() {
        for (pid, want) in [
            (0x0000_3333, CheckResult::Shiny),
            (0x1234_5678, CheckResult::NotShiny),
        ] {
            let (mut gba, p, t, mut h) = egg_hunt();
            let base = setup_daycare(&mut gba, &p, 2);
            write_synthetic_mon(&mut gba, p.player_party, 0xAAAA_0001, 0x9999_0001, 1);
            h.tick(&mut gba, &p, &t, EGG_SETTLE_FRAMES, 3600);
            gba.bus.write_u32(base + DAYCARE_EGG_PID, pid);
            assert_eq!(h.tick(&mut gba, &p, &t, 1, 3600), want);
            assert_eq!((h.attempts, h.last_pid), (1, pid));
        }
    }

    /// Cada passo inverte a direção; fechar 255 sem ovo reseta sem contar.
    #[test]
    fn egg_hunt_paces_and_resets_when_no_egg_is_laid() {
        let (mut gba, p, t, mut h) = egg_hunt();
        let base = setup_daycare(&mut gba, &p, 2);
        // Save feito já no 255: não conta como tentativa do jogo.
        gba.bus.write_u32(base + DAYCARE_STEPS, 0xFF);
        h.tick(&mut gba, &p, &t, EGG_SETTLE_FRAMES + 5, 3600);
        assert!(h.egg.map_frames > 0, "não pode resetar sem ter andado");
        let dir = h.egg.dir;
        gba.bus.write_u32(base + DAYCARE_STEPS, 0x100);
        h.tick(&mut gba, &p, &t, 1, 3600);
        assert_eq!(h.egg.dir, dir ^ 1);
        gba.bus.write_u32(base + DAYCARE_STEPS, 0x1FF);
        h.tick(&mut gba, &p, &t, 2, 3600);
        assert_eq!(h.egg.map_frames, 0, "deveria ter resetado");
        assert_eq!(h.attempts, 0);
    }

    #[test]
    fn egg_hunt_gives_up_when_the_player_cannot_walk() {
        let (mut gba, p, t, mut h) = egg_hunt();
        setup_daycare(&mut gba, &p, 2);
        let r = h.tick(
            &mut gba,
            &p,
            &t,
            EGG_SETTLE_FRAMES + EGG_STUCK_FRAMES + 5,
            3600,
        );
        assert_eq!(r, CheckResult::CannotWalk);
    }

    /// `drive_flee` às cegas (cursor não mapeado) cicla [`FLEE_INPUTS`]
    /// (B → ▼ → ► → A), um por passo, com tap curto + respiro.
    #[test]
    fn wild_drive_flee_cycles_inputs() {
        let mut gba = Gba::new();
        let mut h = Hunter::new();
        let blind = GameProfile {
            action_cursor: None,
            prize_menu: None,
            coins: None,
            quest_log: None,
            saved_party_count: None,
            ..*games::detect("BPEE").unwrap()
        };
        let pressed =
            |gba: &Gba, b: Button| (gba.bus.io.joypad.keyinput() & (1 << (b as u16))) == 0;

        for (step, &btn) in FLEE_INPUTS.iter().enumerate() {
            // Tap: só `btn` pressionado.
            h.flee_frames = step as u32 * FLEE_STEP_FRAMES;
            h.drive_flee(&mut gba, &blind);
            for b in WILD_ALL_BUTTONS {
                assert_eq!(pressed(&gba, b), b == btn, "passo {step} (tap): {b:?}");
            }
            // Respiro: tudo solto.
            h.flee_frames = step as u32 * FLEE_STEP_FRAMES + FLEE_TAP_FRAMES;
            h.drive_flee(&mut gba, &blind);
            for b in WILD_ALL_BUTTONS {
                assert!(!pressed(&gba, b), "passo {step} (respiro): {b:?}");
            }
        }
    }

    /// Com o cursor do menu mapeado, o passo do A só aperta A com o cursor em
    /// CORRER; em LUTAR/BAG/POKÉMON vira B (nunca abre a bag nem o time).
    #[test]
    fn wild_drive_flee_only_confirms_on_run() {
        let mut gba = Gba::new();
        let mut h = Hunter::new();
        let profile = games::detect("BPEE").unwrap();
        let cursor = profile.action_cursor.unwrap();
        let pressed =
            |gba: &Gba, b: Button| (gba.bus.io.joypad.keyinput() & (1 << (b as u16))) == 0;
        let a_step = FLEE_INPUTS.iter().position(|&b| b == Button::A).unwrap() as u32;
        h.flee_frames = a_step * FLEE_STEP_FRAMES;

        for (value, expect_a) in [(0u8, false), (1, false), (2, false), (ACTION_RUN, true)] {
            gba.bus.write_u8(cursor, value);
            h.drive_flee(&mut gba, profile);
            assert_eq!(pressed(&gba, Button::A), expect_a, "cursor {value}: A");
            assert_eq!(pressed(&gba, Button::B), !expect_a, "cursor {value}: B");
        }
    }
}
