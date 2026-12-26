//! Zona atual do jogador e os Pokémon que aparecem nela, lidos **da própria
//! ROM** (tabela `gWildMonHeaders`), pra caça por espécie.
//!
//! As tabelas são achadas pelo formato, não por endereço, então valem pra
//! qualquer revisão e pra ROMs com encontros modificados:
//!   - encontros: entradas de 20 bytes `{grupo, mapa, 0, 0, *grama, *água,
//!     *pedras, *pesca}`, terminadas por `FF FF`;
//!   - nomes das espécies: 11 bytes cada, em ordem de índice interno;
//!   - nomes das zonas: `gRegionMapEntries` (Hoenn) ou `sMapNames` (Kanto).

use crate::games::{GameProfile, HuntMethod, SaveAddr};
use auroragba_core::Gba;

/// Como o Pokémon aparece.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Habitat {
    /// Andando: grama alta, ou o chão das cavernas.
    Land,
    /// Surfando.
    Water,
    /// Pescando, com a vara.
    Fishing(Rod),
}

/// Vara de pescar: cada uma tem a própria lista de peixes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rod {
    Old,
    Good,
    Super,
}

impl Habitat {
    /// Na ordem em que a tela mostra.
    pub const ALL: [Habitat; 5] = [
        Habitat::Land,
        Habitat::Water,
        Habitat::Fishing(Rod::Old),
        Habitat::Fishing(Rod::Good),
        Habitat::Fishing(Rod::Super),
    ];

    /// O alvo genérico do perfil que conduz esta caça: girar no lugar serve na
    /// grama e na água.
    pub fn method(self) -> HuntMethod {
        match self {
            Habitat::Land | Habitat::Water => HuntMethod::WildSpin,
            Habitat::Fishing(_) => HuntMethod::Fishing,
        }
    }

    pub fn title(self, lang: crate::lang::Lang) -> &'static str {
        lang.pick(match self {
            Habitat::Land => ["Andando", "Walking", "Caminando"],
            Habitat::Water => ["Surfando", "Surfing", "Surfeando"],
            Habitat::Fishing(Rod::Old) => ["Vara Velha", "Old Rod", "Caña Vieja"],
            Habitat::Fishing(Rod::Good) => ["Vara Boa", "Good Rod", "Caña Buena"],
            Habitat::Fishing(Rod::Super) => ["Super Vara", "Super Rod", "Supercaña"],
        })
    }

    /// Como se preparar pra caçar neste habitat.
    pub fn tip(self, lang: crate::lang::Lang) -> String {
        let place = match self {
            Habitat::Land => lang
                .pick([
                    "Fique parado na grama alta ou no chão da caverna.",
                    "Stand still in tall grass or on the cave floor.",
                    "Quédate quieto en la hierba alta o en el suelo de la cueva.",
                ])
                .to_string(),
            Habitat::Water => lang
                .pick([
                    "Fique parado na água, surfando.",
                    "Stay still on the water, surfing.",
                    "Quédate quieto en el agua, surfeando.",
                ])
                .to_string(),
            Habitat::Fishing(_) => lang
                .pick([
                    "Fique de frente para a água com a {rod} registrada no SELECT.",
                    "Stand facing the water with the {rod} registered on SELECT.",
                    "Ponte frente al agua con la {rod} registrada en SELECT.",
                ])
                .replace("{rod}", self.title(lang)),
        };
        let rest = lang.pick([
            "A caça foge dos outros e para quando ele aparecer.",
            "The hunt runs from the others and stops when it shows up.",
            "La caza huye de los demás y se detiene cuando aparezca.",
        ]);
        format!("{place} {rest}")
    }

    /// Posição do ponteiro na entrada, 1ª vaga e a chance (%) de cada vaga.
    fn slots(self) -> (usize, usize, &'static [u8]) {
        match self {
            Habitat::Land => (4, 0, &[20, 20, 10, 10, 10, 10, 5, 5, 4, 4, 1, 1]),
            Habitat::Water => (8, 0, &[60, 30, 5, 4, 1]),
            Habitat::Fishing(Rod::Old) => (16, 0, &[70, 30]),
            Habitat::Fishing(Rod::Good) => (16, 2, &[60, 20, 20]),
            Habitat::Fishing(Rod::Super) => (16, 5, &[40, 40, 15, 4, 1]),
        }
    }
}

/// Um Pokémon da zona, num habitat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WildMon {
    pub habitat: Habitat,
    /// Índice interno da espécie.
    pub species: u16,
    /// Chance de um encontro ser dele, em %.
    pub chance: u8,
    pub min_level: u8,
    pub max_level: u8,
}

/// O que procurar numa caça por espécie.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeciesGoal {
    pub mon: WildMon,
    /// Todas as espécies do mesmo habitat. Se só aparecem outras, o jogador está
    /// no lugar errado (grama em vez de água, outra vara).
    pub residents: Vec<u16>,
}

/// Onde o jogador está.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Zone {
    group: u8,
    map: u8,
    section: u8,
}

/// Offsets das tabelas na ROM.
#[derive(Debug, Clone, Copy)]
pub struct WildData {
    headers: usize,
    names: usize,
    /// Tabela de nomes das zonas: `(offset do 1º ponteiro, passo, 1ª zona)`.
    sections: Option<(usize, usize, u8)>,
}

const HEADER_SIZE: usize = 20;
/// Mínimo de zonas pra aceitar a tabela (os jogos têm mais de 90).
const MIN_HEADERS: usize = 50;
const NAME_SIZE: usize = 11;
/// Maior índice interno de espécie com nome próprio (Chimecho).
const MAX_SPECIES: u16 = 411;
/// Primeira zona de Kanto (Pallet) na numeração do FR/LG.
const KANTO_FIRST_SECTION: u8 = 88;

fn rom_off(rom: &[u8], at: usize) -> Option<usize> {
    let p = u32::from_le_bytes(rom.get(at..at + 4)?.try_into().ok()?);
    let off = p.checked_sub(0x0800_0000)? as usize;
    (off < rom.len()).then_some(off)
}

/// Texto do jogo (inglês) → String, até o terminador `FF`.
fn decode(bytes: &[u8]) -> Option<String> {
    let mut out = String::new();
    let mut it = bytes.iter();
    loop {
        let &b = it.next()?;
        out.push(match b {
            0xFF => return Some(out),
            // Código de controle com argumento (nas zonas de R/S, um só: marca o
            // fim do nome curto em "LITTLEROOT TOWN").
            0xFC => {
                it.next();
                continue;
            }
            0x00 => ' ',
            0x1B => 'é',
            0xA1..=0xAA => (b - 0xA1 + b'0') as char,
            0xAB => '!',
            0xAC => '?',
            0xAD => '.',
            0xAE => '-',
            0xB4 => '\'',
            0xB5 => '♂',
            0xB6 => '♀',
            0xBB..=0xD4 => (b - 0xBB + b'A') as char,
            0xD5..=0xEE => (b - 0xD5 + b'a') as char,
            _ => return None,
        });
    }
}

fn encode(text: &str) -> Vec<u8> {
    let mut out: Vec<u8> = text
        .bytes()
        .map(|c| match c {
            b'A'..=b'Z' => c - b'A' + 0xBB,
            _ => 0,
        })
        .collect();
    out.push(0xFF);
    out
}

/// "MR. MIME" → "Mr. Mime"; "FARFETCH'D" → "Farfetch'd"; "MT. MOON" → "Mt. Moon".
fn title_case(name: &str) -> String {
    let mut start = true;
    name.chars()
        .map(|c| {
            let out = if start { c } else { c.to_ascii_lowercase() };
            start = matches!(c, ' ' | '-' | '.');
            out
        })
        .collect()
}

fn find_all<'a>(rom: &'a [u8], pat: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    let first = pat[0];
    (0..rom.len().saturating_sub(pat.len()))
        .filter(move |&i| rom[i] == first && rom[i..].starts_with(pat))
}

impl WildData {
    /// Procura as tabelas na ROM. `None` se não achar os encontros ou os nomes.
    pub fn locate(rom: &[u8]) -> Option<WildData> {
        Some(WildData {
            headers: find_headers(rom)?,
            names: find_names(rom)?,
            sections: find_sections(rom),
        })
    }

    /// Zona atual, ou `None` se o jogador ainda não está num mapa.
    pub fn zone(&self, gba: &mut Gba, profile: &GameProfile) -> Option<Zone> {
        let at = profile.location?;
        // O cabeçalho do mapa começa com um ponteiro pra ROM; antes de o save
        // carregar ele é zero (e grupo/mapa zerados seriam uma cidade de verdade).
        let layout = gba.bus.read_u32(at.map_header);
        if !(0x0800_0000..0x0A00_0000).contains(&layout) {
            return None;
        }
        let block1 = match at.block1 {
            SaveAddr::Fixed(addr) => addr,
            SaveAddr::Ptr(ptr, offset) => {
                let base = gba.bus.read_u32(ptr);
                if !(0x0200_0000..0x0204_0000).contains(&base) {
                    return None;
                }
                base + offset
            }
        };
        Some(Zone {
            group: gba.bus.read_u8(block1),
            map: gba.bus.read_u8(block1 + 1),
            section: gba.bus.read_u8(at.map_header + 0x14),
        })
    }

    /// Nome da zona como no mapa do jogo ("Route 117").
    pub fn zone_name(&self, rom: &[u8], zone: Zone) -> Option<String> {
        let (table, stride, first) = self.sections?;
        let i = zone.section.checked_sub(first)? as usize;
        let at = rom_off(rom, table + i * stride)?;
        let name = decode(rom.get(at..(at + 32).min(rom.len()))?)?;
        (!name.is_empty()).then(|| title_case(&name))
    }

    /// Nome da espécie ("Pikachu").
    pub fn species_name(&self, rom: &[u8], species: u16) -> Option<String> {
        let at = self.names + species as usize * NAME_SIZE;
        decode(rom.get(at..at + NAME_SIZE)?).map(|n| title_case(&n))
    }

    /// Pokémon da zona, por habitat e do mais comum pro mais raro. Vazio = nada
    /// aparece ali.
    pub fn mons(&self, rom: &[u8], zone: Zone) -> Vec<WildMon> {
        let entry = (0..)
            .map(|i| self.headers + i * HEADER_SIZE)
            .take_while(|&e| rom.get(e).is_some_and(|&g| g != 0xFF))
            .find(|&e| rom[e] == zone.group && rom[e + 1] == zone.map);
        let Some(entry) = entry else {
            return Vec::new();
        };
        let mut out: Vec<WildMon> = Vec::new();
        for habitat in Habitat::ALL {
            let from = out.len();
            let (field, first, chances) = habitat.slots();
            let Some(mons) = rom_off(rom, entry + field)
                .filter(|&info| rom[info] != 0) // taxa zero: nunca aparece
                .and_then(|info| rom_off(rom, info + 4))
            else {
                continue;
            };
            for (i, &chance) in chances.iter().enumerate() {
                let at = mons + (first + i) * 4;
                let Some(&[min, max, lo, hi]) = rom.get(at..at + 4) else {
                    break;
                };
                let species = u16::from_le_bytes([lo, hi]);
                if species == 0 {
                    continue;
                }
                match out[from..].iter_mut().find(|m| m.species == species) {
                    Some(m) => {
                        m.chance += chance;
                        m.min_level = m.min_level.min(min);
                        m.max_level = m.max_level.max(max);
                    }
                    None => out.push(WildMon {
                        habitat,
                        species,
                        chance,
                        min_level: min,
                        max_level: max,
                    }),
                }
            }
            out[from..].sort_by_key(|m| std::cmp::Reverse(m.chance));
        }
        out
    }
}

impl SpeciesGoal {
    /// Alvo `mon`, sabendo o que mais aparece na zona (`zone_mons`).
    pub fn new(mon: WildMon, zone_mons: &[WildMon]) -> Self {
        SpeciesGoal {
            mon,
            residents: zone_mons
                .iter()
                .filter(|m| m.habitat == mon.habitat)
                .map(|m| m.species)
                .collect(),
        }
    }
}

/// `true` se `at` parece uma entrada de `gWildMonHeaders`.
fn is_header(rom: &[u8], at: usize) -> bool {
    let Some(e) = rom.get(at..at + HEADER_SIZE) else {
        return false;
    };
    if e[0] == 0xFF || e[2] != 0 || e[3] != 0 {
        return false;
    }
    let mut any = false;
    for f in (4..HEADER_SIZE).step_by(4) {
        if e[f..f + 4] == [0; 4] {
            continue;
        }
        let ok = rom_off(rom, at + f).is_some_and(|info| {
            rom.get(info + 1..info + 4) == Some(&[0; 3])
                && rom_off(rom, info + 4).is_some_and(|m| {
                    rom.get(m..m + 4).is_some_and(|m| {
                        let species = u16::from_le_bytes([m[2], m[3]]);
                        m[0] <= m[1] && m[1] <= 100 && species <= MAX_SPECIES
                    })
                })
        });
        if !ok {
            return false;
        }
        any = true;
    }
    any
}

fn find_headers(rom: &[u8]) -> Option<usize> {
    let mut at = 0;
    while at + HEADER_SIZE < rom.len() {
        let n = (0..)
            .take_while(|i| is_header(rom, at + i * HEADER_SIZE))
            .count();
        if n >= MIN_HEADERS && rom[at + n * HEADER_SIZE..].starts_with(&[0xFF, 0xFF]) {
            return Some(at);
        }
        at += 4;
    }
    None
}

/// Tabela de nomes: Bulbasaur (1) e Ivysaur (2) seguidos, a 11 bytes um do outro.
fn find_names(rom: &[u8]) -> Option<usize> {
    let (one, two) = (encode("BULBASAUR"), encode("IVYSAUR"));
    let found = find_all(rom, &one)
        .find(|&i| rom[i + NAME_SIZE..].starts_with(&two))
        .and_then(|i| i.checked_sub(NAME_SIZE));
    found
}

/// Nomes das zonas: acha o texto das duas primeiras e a tabela que aponta pras
/// duas em sequência.
fn find_sections(rom: &[u8]) -> Option<(usize, usize, u8)> {
    // R/S: `FC 00` entre o nome e o " TOWN".
    let rs = |name: &str| {
        let mut out = encode(name);
        out.pop();
        out.extend([0xFC, 0x00]);
        out.extend(encode(" TOWN"));
        out
    };
    for (a, b, stride, first) in [
        (encode("LITTLEROOT TOWN"), encode("OLDALE TOWN"), 8, 0),
        (rs("LITTLEROOT"), rs("OLDALE"), 8, 0),
        (
            encode("PALLET TOWN"),
            encode("VIRIDIAN CITY"),
            4,
            KANTO_FIRST_SECTION,
        ),
    ] {
        for text in find_all(rom, &a) {
            let ptr = (0x0800_0000 + text as u32).to_le_bytes();
            let table = find_all(rom, &ptr).find(|&t| {
                t % 4 == 0 && rom_off(rom, t + stride).is_some_and(|n| rom[n..].starts_with(&b))
            });
            if let Some(t) = table {
                return Some((t, stride, first));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(rom: &mut [u8], at: usize, bytes: &[u8]) {
        rom[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn put_ptr(rom: &mut [u8], at: usize, to: usize) {
        put(rom, at, &(0x0800_0000 + to as u32).to_le_bytes());
    }

    /// ROM sintética: 60 zonas (grupo 1) com a mesma grama; a zona 7 também pesca.
    fn rom() -> Vec<u8> {
        let mut rom = vec![0u8; 0x4000];
        let (headers, land, fish) = (0x100, 0x1000, 0x1100);
        for i in 0..60 {
            let e = headers + i * HEADER_SIZE;
            put(&mut rom, e, &[1, i as u8, 0, 0]);
            put_ptr(&mut rom, e + 4, land);
        }
        put(&mut rom, headers + 60 * HEADER_SIZE, &[0xFF, 0xFF]);
        put_ptr(&mut rom, headers + 7 * HEADER_SIZE + 16, fish);
        rom[land] = 20;
        put_ptr(&mut rom, land + 4, land + 8);
        for i in 0..12 {
            // Espécie 2 só na última vaga (1%); o resto é a 1.
            let species = if i == 11 { 2 } else { 1 };
            put(
                &mut rom,
                land + 8 + i * 4,
                &[3 + i as u8, 5 + i as u8, species, 0],
            );
        }
        rom[fish] = 30;
        put_ptr(&mut rom, fish + 4, fish + 8);
        for i in 0..10 {
            put(&mut rom, fish + 8 + i * 4, &[5, 10, 1 + i as u8, 0]);
        }
        let names = 0x2000;
        put(&mut rom, names + NAME_SIZE, &encode("BULBASAUR"));
        put(&mut rom, names + 2 * NAME_SIZE, &encode("IVYSAUR"));
        // Zonas no formato de R/S (`FC 00` no meio do nome).
        for (i, name) in ["LITTLEROOT", "OLDALE"].into_iter().enumerate() {
            let at = 0x3000 + i * 0x20;
            let mut text = encode(name);
            text.pop();
            text.extend([0xFC, 0x00]);
            text.extend(encode(" TOWN"));
            put(&mut rom, at, &text);
            put_ptr(&mut rom, 0x3100 + i * 8, at);
        }
        rom
    }

    fn zone(map: u8) -> Zone {
        Zone {
            group: 1,
            map,
            section: 1,
        }
    }

    #[test]
    fn finds_the_tables_and_lists_the_zone() {
        let rom = rom();
        let data = WildData::locate(&rom).unwrap();
        assert_eq!(data.species_name(&rom, 1).unwrap(), "Bulbasaur");
        assert_eq!(data.zone_name(&rom, zone(7)).unwrap(), "Oldale Town");

        // Vagas repetidas somam a chance e juntam os níveis.
        let land = data.mons(&rom, zone(0));
        assert_eq!(land.len(), 2);
        assert_eq!((land[0].species, land[0].chance), (1, 99));
        assert_eq!((land[0].min_level, land[0].max_level), (3, 15));
        assert_eq!((land[1].species, land[1].chance), (2, 1));

        // Cada vara tem as próprias vagas.
        let mons = data.mons(&rom, zone(7));
        let rod = |r| {
            mons.iter()
                .filter(|m| m.habitat == Habitat::Fishing(r))
                .map(|m| m.species)
                .collect::<Vec<_>>()
        };
        assert_eq!(rod(Rod::Old), [1, 2]);
        assert_eq!(rod(Rod::Good), [3, 4, 5]);
        assert_eq!(rod(Rod::Super), [6, 7, 8, 9, 10]);

        assert!(data.mons(&rom, zone(200)).is_empty(), "zona sem selvagens");
    }

    #[test]
    fn no_tables_no_data() {
        assert!(WildData::locate(&[0; 0x1000]).is_none());
    }

    #[test]
    fn names_are_readable() {
        assert_eq!(title_case("MR. MIME"), "Mr. Mime");
        assert_eq!(title_case("FARFETCH'D"), "Farfetch'd");
        assert_eq!(title_case("HO-OH"), "Ho-Oh");
        // Minúsculas e números, sem estourar a soma.
        assert_eq!(decode(&[0xBB, 0xEE, 0xAA, 0xFF]).unwrap(), "Az9");
        assert_eq!(decode(&[0xBB]), None, "sem terminador");
    }

    #[test]
    fn chances_add_up() {
        for h in Habitat::ALL {
            let (_, _, chances) = h.slots();
            assert_eq!(chances.iter().map(|&c| u32::from(c)).sum::<u32>(), 100);
        }
    }
}
