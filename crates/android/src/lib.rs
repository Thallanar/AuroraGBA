//! Bindings JNI para o frontend Android.
//!
//! Compila como `cdylib` e expõe funções `Java_*` chamáveis pelo Kotlin
//! (pacote `com.auroragba`, classe `NativeBridge`). O Kotlin segura um ponteiro
//! opaco (`jlong`) pra instância do [`Gba`] e dirige o loop: carrega a ROM, pede
//! um frame por vez (que também copia o framebuffer pro buffer da UI) e empurra
//! o estado dos botões.

#![allow(non_snake_case)]

#[cfg(target_os = "android")]
mod android_impl {
    use auroragba_core::joypad::Button;
    use auroragba_core::{apu, Gba, SCREEN_HEIGHT, SCREEN_WIDTH};
    use auroragba_link::LinkSession;
    use auroragba_scale::{Scaler, Upscale};
    use auroragba_shiny::games::{self, GameProfile, TargetKind};
    use auroragba_shiny::gfx::RomGfx;
    use auroragba_shiny::lang::Lang;
    use auroragba_shiny::wild::{SpeciesGoal, WildData, WildMon};
    use auroragba_shiny::{CheckResult, EggCounter, Hunter};
    use jni::objects::{JByteArray, JByteBuffer, JClass, JShortArray, JString};
    use jni::sys::{jboolean, jbyteArray, jint, jintArray, jlong, jstring, JNI_FALSE, JNI_TRUE};
    use jni::JNIEnv;
    use std::net::{TcpListener, TcpStream, ToSocketAddrs};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, TryRecvError};
    use std::sync::Arc;
    use std::time::Duration;

    /// Estado que vive atrás do handle: o emulador mais o driver do Shiny Hunter.
    /// O `hunter` precisa persistir entre tentativas (mantém contadores e o PRNG
    /// do host), por isso fica junto do `gba` num único bloco. `profile` é
    /// detectado pelo game code ao carregar a ROM.
    struct Emu {
        gba: Gba,
        hunter: Hunter,
        egg_counter: EggCounter,
        hunting: bool,
        profile: Option<&'static GameProfile>,
        target: usize,
        /// Tabelas de gráficos da ROM (sprites do alvo); localizadas no loadRom.
        rom_gfx: Option<RomGfx>,
        /// Tabelas de encontros da ROM (caça por espécie); localizadas no loadRom.
        wild: Option<WildData>,
        /// Sessão de link cable ativa (`None` = solo). Espelha o desktop.
        link: Option<LinkSession<TcpStream>>,
        /// Conexão de link em andamento numa thread nativa: o canal traz a sessão
        /// pronta; o `renderFrame` a recolhe (na thread de emulação). A thread de
        /// fundo NÃO toca o `Emu` — só o `Sender`.
        link_pending: Option<Receiver<std::io::Result<LinkSession<TcpStream>>>>,
        /// Flag pra cancelar a conexão em andamento (accept/connect cancelável).
        link_cancel: Option<Arc<AtomicBool>>,
        /// Última falha de conexão (mensagem do SO), pra UI mostrar. Consumida
        /// por `linkTakeError`. `None` = nada novo a reportar.
        link_error: Option<String>,
        /// Filtro de upscale (HQx) aplicado ao framebuffer antes de entregar pro
        /// Kotlin. `Off` = framebuffer cru 240×160. Ajustado por `setUpscale`.
        upscale: Upscale,
        /// Scaler (buffers reutilizáveis) + buffer de saída RGBA8 ampliado.
        scaler: Scaler,
        scale_buf: Vec<u8>,
    }

    impl Emu {
        fn new() -> Self {
            Emu {
                gba: Gba::new(),
                hunter: Hunter::new(),
                egg_counter: EggCounter::default(),
                hunting: false,
                profile: None,
                target: 0,
                rom_gfx: None,
                wild: None,
                link: None,
                link_pending: None,
                link_cancel: None,
                link_error: None,
                upscale: Upscale::Off,
                scaler: Scaler::new(),
                scale_buf: Vec::new(),
            }
        }
    }

    /// Inicializa o logger do Android uma única vez (chamado por `create`).
    fn init_logger() {
        use std::sync::Once;
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            android_logger::init_once(
                android_logger::Config::default()
                    .with_max_level(log::LevelFilter::Info)
                    .with_tag("AuroraGBA"),
            );
            log::info!("AuroraGBA native iniciado");
        });
    }

    /// Recupera `&mut Emu` de um handle vindo de `create`.
    ///
    /// # Safety
    /// O ponteiro precisa ser válido e usado por uma única thread (o Kotlin
    /// serializa todas as chamadas na thread de emulação).
    unsafe fn emu<'a>(handle: jlong) -> Option<&'a mut Emu> {
        (handle as *mut Emu).as_mut()
    }

    /// Recupera `&mut Gba` de um handle (atalho pras funções que só mexem no
    /// emulador). Mesma garantia de thread única.
    ///
    /// # Safety
    /// Ver [`emu`].
    unsafe fn gba<'a>(handle: jlong) -> Option<&'a mut Gba> {
        emu(handle).map(|e| &mut e.gba)
    }

    /// Cria uma nova instância do emulador e devolve um ponteiro opaco.
    #[no_mangle]
    pub extern "system" fn Java_com_auroragba_NativeBridge_create(
        _env: JNIEnv,
        _class: JClass,
    ) -> jlong {
        init_logger();
        Box::into_raw(Box::new(Emu::new())) as jlong
    }

    /// Libera a instância do emulador.
    ///
    /// # Safety
    /// `handle` deve ter sido obtido de `create` e ainda não ter sido destruído.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_destroy(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) {
        if handle != 0 {
            drop(Box::from_raw(handle as *mut Emu));
        }
    }

    /// Carrega uma ROM (array de bytes do Kotlin) e faz o direct boot.
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_loadRom(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
        rom: JByteArray,
    ) {
        let Some(emu) = emu(handle) else {
            return;
        };
        let bytes = match env.convert_byte_array(&rom) {
            Ok(b) => b,
            Err(e) => {
                log::error!("loadRom: falha ao ler o array: {e}");
                return;
            }
        };
        log::info!("loadRom: {} bytes", bytes.len());
        emu.gba = Gba::new();
        emu.gba.load_rom(bytes);
        // `reset` faz o direct boot (modo System, SPs, PC em 0x08000000).
        emu.gba.reset();
        // Identifica o jogo pelo game code → perfil do Shiny Hunter (se houver).
        emu.profile = games::detect(&emu.gba.bus.cartridge.game_code());
        // Localiza as tabelas de sprites na ROM (pro painel do hunter).
        emu.rom_gfx = RomGfx::locate(&emu.gba.bus.cartridge.rom);
        emu.wild = emu
            .profile
            .and_then(|_| WildData::locate(&emu.gba.bus.cartridge.rom));
        emu.hunter = Hunter::new();
        emu.egg_counter = EggCounter::default();
        emu.hunting = false;
        emu.target = 0;
        log::info!(
            "loadRom: shiny hunter {}",
            emu.profile.map_or("não suportado", |p| p.name),
        );
    }

    impl Emu {
        /// Copia o frame pro `ByteBuffer` direto. Sem filtro, é o framebuffer cru
        /// (RGBA8 240×160 = 153600 bytes); com um filtro HQx ativo, é o buffer
        /// ampliado (`W·f × H·f × 4`). Não avança a emulação — usado pelo render
        /// normal (após `run_frame`) e pelo Shiny Hunter (frames rodados por
        /// dentro de `huntStep`). O Kotlin dimensiona a textura pelo fator.
        ///
        /// # Safety
        /// `buffer` precisa ser um ByteBuffer direto com capacidade ≥ ao frame
        /// ampliado (o Kotlin aloca pro fator máximo).
        unsafe fn write_framebuffer(&mut self, env: &JNIEnv, buffer: &JByteBuffer) {
            let bytes: &[u8] = if self.upscale == Upscale::Off {
                &self.gba.bus.ppu.framebuffer[..]
            } else {
                let fb = &self.gba.bus.ppu.framebuffer[..];
                let (ow, oh) = self.scaler.scale(
                    self.upscale,
                    fb,
                    SCREEN_WIDTH,
                    SCREEN_HEIGHT,
                    &mut self.scale_buf,
                );
                &self.scale_buf[..ow * oh * 4]
            };
            let dst = match env.get_direct_buffer_address(buffer) {
                Ok(p) if !p.is_null() => p,
                _ => {
                    log::error!("write_framebuffer: ByteBuffer não é direto");
                    return;
                }
            };
            let cap = env.get_direct_buffer_capacity(buffer).unwrap_or(0);
            if cap < bytes.len() {
                log::error!(
                    "write_framebuffer: buffer pequeno ({cap} < {})",
                    bytes.len()
                );
                return;
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
        }
    }

    /// Roda um frame e copia o framebuffer (RGBA8, 240×160 = 153600 bytes) pro
    /// `ByteBuffer` direto fornecido pelo Kotlin.
    ///
    /// # Safety
    /// `handle` precisa ser válido e `buffer` precisa ser um ByteBuffer direto
    /// com capacidade ≥ tamanho do framebuffer.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_renderFrame(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
        buffer: JByteBuffer,
    ) {
        let Some(emu) = emu(handle) else {
            return;
        };
        step_frame(emu);
        emu.write_framebuffer(&env, &buffer);
    }

    /// Roda um frame SEM copiar o framebuffer (nem aplicar o upscale). O
    /// fast-forward usa isso nos frames que não vão pra tela: o filtro (HQ4x
    /// ~2 ms) só precisa rodar no frame visível.
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_runFrame(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) {
        if let Some(emu) = emu(handle) {
            step_frame(emu);
        }
    }

    /// Avança um frame (link ou solo) e limita o buffer de áudio. Comum a
    /// `renderFrame` e `runFrame`.
    fn step_frame(emu: &mut Emu) {
        // Recolhe uma conexão de link que tenha ficado pronta (na thread de
        // emulação, dona do `Emu`).
        poll_link(emu);
        if let Some(session) = &mut emu.link {
            // Link event-driven: o master roda até o jogo armar cada
            // transferência e troca pela rede; o child espelha. Se o parceiro
            // sumir, degrada pra solo (cabo "puxado").
            if let Err(e) = session.run_frame(&mut emu.gba) {
                log::warn!("link caiu ({e}) — seguindo solo");
                emu.link = None;
                emu.gba.link_configure(false, 0);
            }
        } else {
            emu.gba.run_frame();
        }
        // O áudio fica no buffer do APU e é consumido por `drainAudio`. Limite de
        // segurança: se ninguém estiver drenando, não deixa o buffer crescer sem
        // fim (mantém ~1 s de áudio estéreo).
        let buf = &mut emu.gba.bus.apu.buffer;
        let cap = apu::OUTPUT_RATE as usize * 2;
        if buf.len() > cap {
            buf.drain(..buf.len() - cap);
        }
    }

    /// Copia o framebuffer atual pro `ByteBuffer` sem avançar a emulação. O Shiny
    /// Hunter usa isso pra mostrar o frame depois de `huntStep` (que já rodou os
    /// frames por dentro).
    ///
    /// # Safety
    /// `handle` válido; `buffer` direto com capacidade suficiente.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_copyFramebuffer(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
        buffer: JByteBuffer,
    ) {
        if let Some(emu) = emu(handle) {
            emu.write_framebuffer(&env, &buffer);
        }
    }

    /// Define o filtro de upscale pela chave do algoritmo (`"off"`, `"hq2x"`,
    /// `"xbrz3x"`, …; ver [`Upscale::key`]). Chave desconhecida cai em `Off`. A
    /// partir do próximo frame, `write_framebuffer` entrega o buffer ampliado; o
    /// Kotlin dimensiona a textura por `240·f × 160·f` (fator derivado da chave).
    ///
    /// A chave carrega o algoritmo *e* o fator, então HQ2x e xBRZ2x (mesmo fator,
    /// filtros diferentes) não colidem — o antigo contrato por `int` não distinguia.
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_setUpscale(
        mut env: JNIEnv,
        _class: JClass,
        handle: jlong,
        key: JString,
    ) {
        let key: String = match env.get_string(&key) {
            Ok(s) => s.into(),
            Err(e) => {
                log::error!("setUpscale: chave inválida: {e}");
                return;
            }
        };
        if let Some(emu) = emu(handle) {
            emu.upscale = Upscale::from_key(&key);
        }
    }

    /// Atualiza o estado dos botões. `mask` usa a ordem de bits do KEYINPUT do
    /// GBA: bit0=A, 1=B, 2=Select, 3=Start, 4=Right, 5=Left, 6=Up, 7=Down,
    /// 8=R, 9=L (1 = pressionado).
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_setButtons(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
        mask: jint,
    ) {
        let Some(gba) = gba(handle) else {
            return;
        };
        const BUTTONS: [Button; 10] = [
            Button::A,
            Button::B,
            Button::Select,
            Button::Start,
            Button::Right,
            Button::Left,
            Button::Up,
            Button::Down,
            Button::R,
            Button::L,
        ];
        let mask = mask as u32;
        for (bit, button) in BUTTONS.iter().enumerate() {
            gba.bus
                .io
                .joypad
                .set_button(*button, mask & (1 << bit) != 0);
        }
    }

    /// Copia até `out.len()` amostras (i16 intercaladas L,R a 32768 Hz) do buffer
    /// do APU pro array do Kotlin, removendo-as do buffer. Devolve quantas copiou.
    /// O Kotlin escreve isso num `AudioTrack` a 32768 Hz estéreo.
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_drainAudio(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
        out: JShortArray,
    ) -> jint {
        let Some(gba) = gba(handle) else {
            return 0;
        };
        let buf = &mut gba.bus.apu.buffer;
        if buf.is_empty() {
            return 0;
        }
        let cap = env.get_array_length(&out).unwrap_or(0) as usize;
        let n = buf.len().min(cap);
        if n == 0 || env.set_short_array_region(&out, 0, &buf[..n]).is_err() {
            return 0;
        }
        buf.drain(..n);
        n as jint
    }

    // ───────────────────────── saves (.sav + estados) ───────────────────────
    //
    // O Kotlin chaveia os arquivos pelo *game code* e persiste em `filesDir`
    // (armazenamento privado do app, sem permissão). Espelha o desktop:
    // `.sav` (backup da pilha/EEPROM do cartucho) é automático; os save states
    // são acionados pelo menu. Tudo roda na thread de emulação (acesso ao
    // ponteiro), igual às demais funções desta ponte.

    /// Game code (4 chars do cabeçalho da ROM). Vazio se não houver ROM/handle.
    /// É a chave dos arquivos de save no lado Kotlin.
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_gameCode(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jstring {
        let code = gba(handle)
            .map(|g| g.bus.cartridge.game_code())
            .unwrap_or_default();
        env.new_string(code)
            .map(|s| s.into_raw())
            .unwrap_or(std::ptr::null_mut())
    }

    /// O jogo carregado tem memória de save (.sav)?
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_hasSave(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jboolean {
        match gba(handle) {
            Some(g) if g.bus.cartridge.has_save() => JNI_TRUE,
            _ => JNI_FALSE,
        }
    }

    /// O backup foi alterado desde a última gravação? (Decide se vale gravar.)
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_backupDirty(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jboolean {
        match gba(handle) {
            Some(g) if g.bus.cartridge.dirty => JNI_TRUE,
            _ => JNI_FALSE,
        }
    }

    /// Marca o backup como gravado (chamar após escrever o `.sav` em disco).
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_clearBackupDirty(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) {
        if let Some(g) = gba(handle) {
            g.bus.cartridge.dirty = false;
        }
    }

    /// Devolve uma cópia dos bytes do backup (.sav) pra gravar em disco. Array
    /// vazio se não houver save/handle.
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_saveBackup(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jbyteArray {
        let bytes = gba(handle)
            .map(|g| g.bus.cartridge.backup_bytes().to_vec())
            .unwrap_or_default();
        env.byte_array_from_slice(&bytes)
            .map(|a| a.into_raw())
            .unwrap_or(std::ptr::null_mut())
    }

    /// Carrega um `.sav` lido do disco. Devolve `true` se o tamanho bateu com o
    /// esperado pelo tipo de save detectado.
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_loadBackup(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
        data: JByteArray,
    ) -> jboolean {
        let Some(gba) = gba(handle) else {
            return JNI_FALSE;
        };
        let Ok(bytes) = env.convert_byte_array(&data) else {
            return JNI_FALSE;
        };
        if gba.bus.cartridge.load_backup(&bytes) {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    }

    /// Serializa o estado completo do emulador (save state) pra gravar em disco.
    /// Array vazio se não houver handle.
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_saveState(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jbyteArray {
        let blob = gba(handle).map(|g| g.save_state()).unwrap_or_default();
        env.byte_array_from_slice(&blob)
            .map(|a| a.into_raw())
            .unwrap_or(std::ptr::null_mut())
    }

    /// Restaura um save state lido do disco por cima do jogo atual. Devolve
    /// `true` se o blob é válido e bate com a ROM carregada.
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_loadState(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
        data: JByteArray,
    ) -> jboolean {
        let Some(gba) = gba(handle) else {
            return JNI_FALSE;
        };
        let Ok(bytes) = env.convert_byte_array(&data) else {
            return JNI_FALSE;
        };
        match gba.load_state(&bytes) {
            Ok(()) => JNI_TRUE,
            Err(e) => {
                log::warn!("loadState rejeitado: {e:?}");
                JNI_FALSE
            }
        }
    }

    // ───────────────────────────── Shiny Hunter ─────────────────────────────
    //
    // O jogo precisa estar parado na frente do alvo com o save carregado. A
    // caça roda na thread GL via `huntStep` (lote de frames por chamada): o
    // Hunter amassa A, injeta a seed do RNG e, a cada encontro, checa se é shiny
    // e dá soft-reset se não for. A UI lê os contadores pelos getters.

    /// O jogo carregado é suportado pelo Shiny Hunter (perfil detectado)?
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntSupported(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jboolean {
        match emu(handle) {
            Some(e) if e.profile.is_some() => JNI_TRUE,
            _ => JNI_FALSE,
        }
    }

    /// Nome do jogo no perfil do Shiny Hunter (vazio se não suportado).
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntGameName(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jstring {
        let name = emu(handle).and_then(|e| e.profile).map_or("", |p| p.name);
        env.new_string(name)
            .map(|s| s.into_raw())
            .unwrap_or(std::ptr::null_mut())
    }

    /// Quantos alvos o perfil do jogo oferece.
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntTargetCount(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jint {
        emu(handle)
            .and_then(|e| e.profile)
            .map_or(0, |p| p.targets.len() as jint)
    }

    /// Idioma pedido pelo Kotlin (tag como `"pt"`, `"en"`, `"es"`).
    fn lang_of(env: &mut JNIEnv, lang: &JString) -> Lang {
        env.get_string(lang)
            .map(|s| Lang::from_tag(&String::from(s)))
            .unwrap_or_default()
    }

    /// Nome de exibição do alvo `i` no idioma `lang`, sem o sufixo de grupo
    /// ("Beldum"; o selvagem vira "Qualquer selvagem"). Vazio se fora do intervalo.
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntTargetName(
        mut env: JNIEnv,
        _class: JClass,
        handle: jlong,
        i: jint,
        lang: JString,
    ) -> jstring {
        let lang = lang_of(&mut env, &lang);
        let name = emu(handle)
            .and_then(|e| e.profile)
            .and_then(|p| p.targets.get(i as usize))
            .map_or("", |t| t.display_name(lang));
        jstr(&env, name)
    }

    /// Grupo do alvo `i` na tela de escolha: 0 lendário, 1 inicial, 2 presente,
    /// 3 selvagem, 4 cassino, 5 ovo (-1 se fora do intervalo).
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntTargetKind(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
        i: jint,
    ) -> jint {
        emu(handle)
            .and_then(|e| e.profile)
            .and_then(|p| p.targets.get(i as usize))
            .map_or(-1, |t| match t.kind() {
                TargetKind::Legendary => 0,
                TargetKind::Starter => 1,
                TargetKind::Gift => 2,
                TargetKind::Wild => 3,
                TargetKind::GameCorner => 4,
                TargetKind::Egg => 5,
            })
    }

    /// Passos pra chocar o próximo ovo do time: 0 = chocando agora, -1 = sem ovo
    /// (ou jogo não suportado). Chamar uma vez por frame.
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_eggSteps(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jint {
        let Some(emu) = emu(handle) else {
            return -1;
        };
        let Some(profile) = emu.profile else {
            return -1;
        };
        emu.egg_counter
            .update(&mut emu.gba, profile)
            .map_or(-1, |n| n as jint)
    }

    /// Moedas do cassino no save carregado (-1 se o jogo não tem ou o save ainda
    /// não carregou). Pro aviso de moedas insuficientes.
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntCoins(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jint {
        let Some(emu) = emu(handle) else {
            return -1;
        };
        let Some(profile) = emu.profile else {
            return -1;
        };
        auroragba_shiny::read_coins(&mut emu.gba, profile).map_or(-1, jint::from)
    }

    /// Preço em moedas do alvo `i` (0 se não é prêmio do cassino).
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntPrice(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
        i: jint,
    ) -> jint {
        emu(handle)
            .and_then(|e| e.profile)
            .and_then(|p| p.targets.get(i as usize))
            .map_or(0, |t| match t.method {
                auroragba_shiny::games::HuntMethod::GameCornerPrize { price, .. } => {
                    jint::from(price)
                }
                _ => 0,
            })
    }

    /// Ajuda "Como usar" do alvo `i` no idioma `lang` (mesmo conteúdo do
    /// desktop, de `auroragba_shiny::help`). `None` se o jogo/alvo é inválido.
    unsafe fn help_of(handle: jlong, i: jint, lang: Lang) -> Option<auroragba_shiny::help::Help> {
        let profile = emu(handle)?.profile?;
        let target = profile.targets.get(usize::try_from(i).ok()?)?;
        Some(auroragba_shiny::help::help_for(profile, target, lang))
    }

    fn jstr(env: &JNIEnv, s: &str) -> jstring {
        env.new_string(s)
            .map(|s| s.into_raw())
            .unwrap_or(std::ptr::null_mut())
    }

    /// Título do modo de caça do alvo `i` (ex.: "Iniciais de Kanto").
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntHelpTitle(
        mut env: JNIEnv,
        _class: JClass,
        handle: jlong,
        i: jint,
        lang: JString,
    ) -> jstring {
        let lang = lang_of(&mut env, &lang);
        jstr(&env, help_of(handle, i, lang).map_or("", |h| h.title))
    }

    /// Texto explicativo (passo a passo) do alvo `i`.
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntHelpBody(
        mut env: JNIEnv,
        _class: JClass,
        handle: jlong,
        i: jint,
        lang: JString,
    ) -> jstring {
        let lang = lang_of(&mut env, &lang);
        let body = help_of(handle, i, lang).map(|h| h.body).unwrap_or_default();
        jstr(&env, &body)
    }

    /// Nome-base do vídeo de exemplo do alvo `i` (asset `hunter_help/<nome>.mp4`),
    /// ou vazio se o modo ainda não tem vídeo.
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntHelpVideo(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
        i: jint,
    ) -> jstring {
        // O vídeo não depende do idioma.
        let stem = help_of(handle, i, Lang::Pt)
            .and_then(|h| h.video)
            .map_or("", |v| v.stem());
        jstr(&env, stem)
    }

    /// Inicia a caça no alvo `target`. Reinicia o Hunter (zera contadores e
    /// re-semeia o PRNG do host). Devolve `false` se o jogo não é suportado ou o
    /// alvo é inválido.
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntStart(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
        target: jint,
    ) -> jboolean {
        let Some(emu) = emu(handle) else {
            return JNI_FALSE;
        };
        let Some(profile) = emu.profile else {
            return JNI_FALSE;
        };
        if target < 0 || target as usize >= profile.targets.len() {
            return JNI_FALSE;
        }
        emu.target = target as usize;
        emu.hunter = Hunter::new();
        emu.hunting = true;
        JNI_TRUE
    }

    /// Pokémon da zona atual do jogador (vazio se não está num mapa).
    fn zone_mons(emu: &mut Emu) -> Vec<WildMon> {
        let (Some(data), Some(profile)) = (emu.wild, emu.profile) else {
            return Vec::new();
        };
        data.zone(&mut emu.gba, profile)
            .map(|z| data.mons(&emu.gba.bus.cartridge.rom, z))
            .unwrap_or_default()
    }

    /// Zona atual e o que aparece nela, pra caça por espécie. A 1ª linha é o nome
    /// da zona; cada uma das outras é um Pokémon, com campos separados por tab:
    /// `espécie, nome, chance %, nível mín., nível máx., habitat, preparo`.
    /// Vazio = o jogador não está num mapa (save não carregado).
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntZone(
        mut env: JNIEnv,
        _class: JClass,
        handle: jlong,
        lang: JString,
    ) -> jstring {
        let lang = lang_of(&mut env, &lang);
        let text = emu(handle).and_then(|emu| {
            let (data, profile) = (emu.wild?, emu.profile?);
            let zone = data.zone(&mut emu.gba, profile)?;
            let rom = &emu.gba.bus.cartridge.rom;
            let mut out = data.zone_name(rom, zone).unwrap_or_else(|| "—".into());
            for m in data.mons(rom, zone) {
                out.push_str(&format!(
                    "\n{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    m.species,
                    data.species_name(rom, m.species).unwrap_or_default(),
                    m.chance,
                    m.min_level,
                    m.max_level,
                    m.habitat.title(lang),
                    m.habitat.tip(lang),
                ));
            }
            Some(out)
        });
        jstr(&env, &text.unwrap_or_default())
    }

    /// Inicia a caça por espécie no Pokémon `i` da lista do `huntZone`. `species`
    /// confere que a zona ainda é a mesma da lista. Devolve o índice do alvo do
    /// perfil que conduz a caça, ou -1 se não deu.
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntStartSpecies(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
        i: jint,
        species: jint,
    ) -> jint {
        let start = || {
            let emu = emu(handle)?;
            let mons = zone_mons(emu);
            let mon = *mons.get(usize::try_from(i).ok()?)?;
            let method = mon.habitat.method();
            let target = emu
                .profile?
                .targets
                .iter()
                .position(|t| t.method == method)?;
            if jint::from(mon.species) != species {
                return None;
            }
            emu.target = target;
            emu.hunter = Hunter::for_species(SpeciesGoal::new(mon, &mons));
            emu.hunting = true;
            Some(target as jint)
        };
        start().unwrap_or(-1)
    }

    /// Nome da espécie (índice interno), como na ROM. Vazio se não der.
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_speciesName(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
        species: jint,
    ) -> jstring {
        let name = emu(handle).and_then(|e| {
            e.wild?
                .species_name(&e.gba.bus.cartridge.rom, u16::try_from(species).ok()?)
        });
        jstr(&env, &name.unwrap_or_default())
    }

    /// Título (`body` falso) ou passo a passo da ajuda da caça por espécie.
    ///
    /// # Safety
    /// Chamado pela JVM.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_speciesHelp(
        mut env: JNIEnv,
        _class: JClass,
        lang: JString,
        body: jboolean,
    ) -> jstring {
        let help = auroragba_shiny::help::species_help(lang_of(&mut env, &lang));
        jstr(&env, if body != 0 { &help.body } else { help.title })
    }

    /// Para a caça (sem resetar contadores).
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntStop(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) {
        if let Some(e) = emu(handle) {
            e.hunting = false;
        }
    }

    /// Roda um lote de `batch` frames da caça. Devolve [`HUNT_CONTINUE`] (segue),
    /// [`HUNT_SHINY`] (achou: a caça para sozinha e o controle volta pro jogador
    /// ver a batalha), [`HUNT_PARTY_FULL`] (presente com o time cheio: a caça
    /// para e a UI pede pra liberar um slot), [`HUNT_NOT_ENOUGH_COINS`] ou
    /// [`HUNT_CANNOT_FISH`] (a vara não lança). O áudio gerado é descartado.
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntStep(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
        batch: jint,
    ) -> jint {
        let Some(emu) = emu(handle) else {
            return HUNT_CONTINUE;
        };
        if !emu.hunting {
            return HUNT_CONTINUE;
        }
        let Some(profile) = emu.profile else {
            emu.hunting = false;
            return HUNT_CONTINUE;
        };
        let Some(target) = profile.targets.get(emu.target) else {
            emu.hunting = false;
            return HUNT_CONTINUE;
        };
        // `hunter` e `gba` são campos disjuntos: dá pra emprestar os dois.
        let result = emu
            .hunter
            .tick(&mut emu.gba, profile, target, batch.max(1) as u32, 60 * 60);
        // Não tocamos o áudio da caça; limpa pra não crescer o buffer.
        emu.gba.bus.apu.buffer.clear();
        match result {
            CheckResult::Shiny => {
                emu.hunting = false;
                HUNT_SHINY
            }
            CheckResult::PartyFull => {
                emu.hunting = false;
                HUNT_PARTY_FULL
            }
            CheckResult::NotEnoughCoins => {
                emu.hunting = false;
                HUNT_NOT_ENOUGH_COINS
            }
            CheckResult::CannotFish => {
                emu.hunting = false;
                HUNT_CANNOT_FISH
            }
            CheckResult::EggWaiting => {
                emu.hunting = false;
                HUNT_EGG_WAITING
            }
            CheckResult::DaycareEmpty => {
                emu.hunting = false;
                HUNT_DAYCARE_EMPTY
            }
            CheckResult::CannotWalk => {
                emu.hunting = false;
                HUNT_CANNOT_WALK
            }
            CheckResult::Found => {
                emu.hunting = false;
                HUNT_FOUND
            }
            CheckResult::WrongSpot => {
                emu.hunting = false;
                HUNT_WRONG_SPOT
            }
            CheckResult::NotReady | CheckResult::NotShiny => HUNT_CONTINUE,
        }
    }

    /// Códigos do `huntStep` (espelhados no `NativeBridge.kt`).
    const HUNT_CONTINUE: jint = 0;
    const HUNT_SHINY: jint = 1;
    const HUNT_PARTY_FULL: jint = 2;
    const HUNT_NOT_ENOUGH_COINS: jint = 3;
    const HUNT_CANNOT_FISH: jint = 4;
    const HUNT_EGG_WAITING: jint = 5;
    const HUNT_DAYCARE_EMPTY: jint = 6;
    const HUNT_CANNOT_WALK: jint = 7;
    const HUNT_FOUND: jint = 8;
    const HUNT_WRONG_SPOT: jint = 9;

    /// Número de tentativas (resets) da caça atual.
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntAttempts(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jlong {
        emu(handle).map_or(0, |e| e.hunter.attempts as jlong)
    }

    /// A caça está ativa?
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntIsHunting(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jboolean {
        match emu(handle) {
            Some(e) if e.hunting => JNI_TRUE,
            _ => JNI_FALSE,
        }
    }

    /// Espécie (índice interno) lida no último encontro — confirma que a caça
    /// parou no Pokémon certo.
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntLastSpecies(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jint {
        emu(handle).map_or(0, |e| e.hunter.last_species as jint)
    }

    /// Menor `shiny_value` já visto nesta caça (`0xFFFF` = nada ainda).
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntBestShinyValue(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jint {
        emu(handle).map_or(0xFFFF, |e| e.hunter.best_shiny_value as jint)
    }

    /// Decodifica o sprite de frente do alvo `target` (64×64) direto da ROM e
    /// devolve os pixels em ARGB8888 (`0xAARRGGBB`, índice 0 = transparente),
    /// prontos pra um `Bitmap` do Kotlin. Array vazio se não der (sem perfil/gfx,
    /// espécie fora da tabela). `shiny` escolhe a paleta normal ou a shiny.
    ///
    /// Alvo selvagem "qualquer" (espécie 0) usa a espécie do **último
    /// encontro** (`hunter.last_species`), como o painel do desktop; vazio até o
    /// 1º encontro.
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_huntTargetSprite(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
        target: jint,
        shiny: jboolean,
    ) -> jintArray {
        let Some(emu) = emu(handle) else {
            return sprite_argb(&env, None, 0, false);
        };
        let Some(profile) = emu.profile else {
            return sprite_argb(&env, None, 0, false);
        };
        let Some(t) = profile.targets.get(target as usize) else {
            return sprite_argb(&env, None, 0, false);
        };
        let species = if let Some(goal) = emu.hunter.goal().filter(|_| !emu.hunter.found) {
            goal.mon.species
        } else if t.species != 0 {
            t.species
        } else {
            emu.hunter.last_species
        };
        sprite_argb(&env, Some(emu), species, shiny != 0)
    }

    /// Sprite de frente da espécie, na paleta normal (mesmo formato do
    /// `huntTargetSprite`).
    ///
    /// # Safety
    /// `handle` válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_speciesSprite(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
        species: jint,
    ) -> jintArray {
        sprite_argb(&env, emu(handle).map(|e| &*e), species as u16, false)
    }

    /// Sprite 64×64 em ARGB8888; array vazio se não der.
    fn sprite_argb(env: &JNIEnv, emu: Option<&Emu>, species: u16, shiny: bool) -> jintArray {
        let empty = || {
            env.new_int_array(0)
                .map(|a| a.into_raw())
                .unwrap_or(std::ptr::null_mut())
        };
        let Some((emu, gfx)) = emu.and_then(|e| Some((e, e.rom_gfx?))) else {
            return empty();
        };
        if species == 0 {
            return empty();
        }
        let Some(sprite) = gfx.decode_front(&emu.gba.bus.cartridge.rom, species, shiny) else {
            return empty();
        };
        // RGBA (bytes) → ARGB (i32 por pixel) pro Bitmap.ARGB_8888 do Android.
        let px: Vec<jint> = sprite
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| {
                ((c[3] as i32) << 24) | ((c[0] as i32) << 16) | ((c[1] as i32) << 8) | c[2] as i32
            })
            .collect();
        match env.new_int_array(px.len() as jint) {
            Ok(arr) if env.set_int_array_region(&arr, 0, &px).is_ok() => arr.into_raw(),
            _ => empty(),
        }
    }

    // ===== Link cable (Fase Link, L3) ===================================
    //
    // A conexão (accept/connect) bloqueia, então roda numa thread nativa: ela só
    // fala com o `Sender`, e a thread de emulação (dona do `Emu`) recolhe a
    // sessão pronta no `renderFrame`/`linkStatus` via `poll_link`. O Kotlin só
    // faz chamadas não-bloqueantes (start/cancel/status), espelhando o painel do
    // desktop. Wire/protocolo são os do crate portátil — cross-platform.

    /// Intervalo do loop cancelável de accept/connect.
    const POLL_INTERVAL: Duration = Duration::from_millis(100);

    fn link_cancelled() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::Interrupted, "conexão cancelada")
    }

    /// Hospeda e espera o parceiro (accept não-bloqueante, cancelável). ID 0.
    fn connect_host(port: u16, cancel: &AtomicBool) -> std::io::Result<LinkSession<TcpStream>> {
        let listener = TcpListener::bind(("0.0.0.0", port))?;
        listener.set_nonblocking(true)?;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(link_cancelled());
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false)?;
                    stream.set_nodelay(true)?;
                    return LinkSession::establish(stream, 0, None);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(POLL_INTERVAL);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Conecta no host, tentando de novo enquanto ele não sobe (cancelável). ID 1.
    fn connect_join(addr: &str, cancel: &AtomicBool) -> std::io::Result<LinkSession<TcpStream>> {
        let target = addr.to_socket_addrs()?.next().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "endereço sem destino")
        })?;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(link_cancelled());
            }
            match TcpStream::connect_timeout(&target, POLL_INTERVAL) {
                Ok(stream) => {
                    stream.set_nodelay(true)?;
                    return LinkSession::establish(stream, 1, None);
                }
                Err(_) => std::thread::sleep(POLL_INTERVAL),
            }
        }
    }

    /// Dispara uma conexão numa thread nativa e guarda o canal/cancel no `Emu`.
    /// A thread só usa o `Sender` — não toca o `Emu`.
    fn start_link(
        emu: &mut Emu,
        connect: impl FnOnce(Arc<AtomicBool>) -> std::io::Result<LinkSession<TcpStream>>
            + Send
            + 'static,
    ) {
        cancel_link(emu); // descarta qualquer tentativa anterior
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let thread_cancel = cancel.clone();
        std::thread::spawn(move || {
            let _ = tx.send(connect(thread_cancel));
        });
        emu.link_pending = Some(rx);
        emu.link_cancel = Some(cancel);
    }

    /// Recolhe a sessão pronta (se houver). Chamado na thread de emulação.
    fn poll_link(emu: &mut Emu) {
        let Some(rx) = &emu.link_pending else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(session)) => {
                emu.gba.link_configure(true, session.id);
                emu.link = Some(session);
                emu.link_pending = None;
                emu.link_cancel = None;
                log::info!("link conectado");
            }
            Ok(Err(e)) => {
                // Cancelamento (Interrupted) é silencioso; o resto vira aviso
                // pra UI (ex.: "Permission denied", "Address already in use").
                if e.kind() != std::io::ErrorKind::Interrupted {
                    log::warn!("link falhou: {e}");
                    emu.link_error = Some(e.to_string());
                }
                emu.link_pending = None;
                emu.link_cancel = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                emu.link_pending = None;
                emu.link_cancel = None;
            }
        }
    }

    /// Sinaliza cancelamento e descarta a tentativa pendente.
    fn cancel_link(emu: &mut Emu) {
        if let Some(c) = &emu.link_cancel {
            c.store(true, Ordering::Relaxed);
        }
        emu.link_pending = None;
        emu.link_cancel = None;
    }

    /// Começa a hospedar um link na porta `port` (thread de fundo). Não bloqueia.
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_linkStartHost(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
        port: jint,
    ) {
        if let Some(emu) = emu(handle) {
            let port = port as u16;
            start_link(emu, move |cancel| connect_host(port, &cancel));
        }
    }

    /// Começa a conectar num host `addr` ("ip:porta") (thread de fundo).
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_linkStartJoin(
        mut env: JNIEnv,
        _class: JClass,
        handle: jlong,
        addr: JString,
    ) {
        let Some(emu) = emu(handle) else {
            return;
        };
        let addr: String = match env.get_string(&addr) {
            Ok(s) => s.into(),
            Err(e) => {
                log::error!("linkStartJoin: endereço inválido: {e}");
                return;
            }
        };
        start_link(emu, move |cancel| connect_join(&addr, &cancel));
    }

    /// Cancela a conexão de link em andamento.
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_linkCancel(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) {
        if let Some(emu) = emu(handle) {
            cancel_link(emu);
        }
    }

    /// Encerra a sessão de link ativa, voltando ao solo.
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_linkDisconnect(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) {
        if let Some(emu) = emu(handle) {
            cancel_link(emu);
            if emu.link.take().is_some() {
                emu.gba.link_configure(false, 0);
            }
        }
    }

    /// Estado do link: 0 = ocioso, 1 = conectando, 2 = conectado. Também recolhe
    /// a sessão pronta (pra a UI ver o "conectado" mesmo sem um frame rodando).
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_linkStatus(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jint {
        let Some(emu) = emu(handle) else {
            return 0;
        };
        poll_link(emu);
        if emu.link.is_some() {
            2
        } else if emu.link_pending.is_some() {
            1
        } else {
            0
        }
    }

    /// Papel na mesa: 0 = host (parent), 1 = convidado (child), -1 = sem link.
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_linkRole(
        _env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jint {
        match emu(handle).and_then(|e| e.link.as_ref()) {
            Some(s) => s.id as jint,
            None => -1,
        }
    }

    /// Consome a última falha de conexão (string vazia = nada novo). A UI mostra
    /// num toast pra o usuário ver POR QUE não conectou.
    ///
    /// # Safety
    /// `handle` precisa ser válido.
    #[no_mangle]
    pub unsafe extern "system" fn Java_com_auroragba_NativeBridge_linkTakeError(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
    ) -> jstring {
        let msg = emu(handle)
            .and_then(|e| e.link_error.take())
            .unwrap_or_default();
        env.new_string(msg)
            .map(|s| s.into_raw())
            .unwrap_or(std::ptr::null_mut())
    }
}

// Stub para builds não-Android (permite cargo check no host).
#[cfg(not(target_os = "android"))]
pub fn _placeholder() {}
