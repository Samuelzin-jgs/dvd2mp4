// DVD → MP4 1440p 59,94fps. Toda a conversão é feita pelo ffmpeg (demuxer dvdvideo).
#![windows_subsystem = "windows"]
use fltk::{app, button::{Button, CheckButton}, menu::Choice, dialog, enums::{Align, CallbackTrigger, Color, ColorDepth, Event, Font, FrameType}, frame::Frame, image::{PngImage, SharedImage, SvgImage}, misc::Progress, prelude::*, text::{TextBuffer, TextDisplay}, valuator::HorNiceSlider, window::Window};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::{cell::RefCell, rc::Rc};

mod motor;
mod preview;
mod remux;
mod theme;
use motor::{Chain, Span};

const DRIVE: &str = "/dev/sr0";
const FORMATS: [&str; 3] = ["MP4", "MKV", "MOV"];
/// Formato (contêiner) escolhido na janela (índice em FORMATS).
static FMT: AtomicUsize = AtomicUsize::new(0);

/// (altura, bitrate que o YouTube recomenda pra 60fps em Mbps)
const RESOLUTIONS: [(u32, f64); 3] = [(1080, 12.0), (1440, 24.0), (2160, 53.0)];
/// Resolução escolhida na janela (índice em RESOLUTIONS); padrão 1440p.
static RES: AtomicUsize = AtomicUsize::new(1);

/// Proporção da imagem: a anotada no disco, ou forçada quando ele está marcado errado (gravação larga que aparece espremida em 4:3).
const ASPECTS: [&str; 3] = ["Automática", "4:3", "16:9"];
/// Proporção escolhida na aba MP4 (índice em ASPECTS). É de cada disco: não fica salva.
static ASPECT: AtomicUsize = AtomicUsize::new(0);

/// A proporção numa conta do ffmpeg.
fn dar() -> &'static str {
    ["dar", "4/3", "16/9"][ASPECT.load(Ordering::SeqCst)]
}

/// Cópia sem recomprimir: só muda a proporção anotada no arquivo.
fn aspect_args(aspect: usize) -> Vec<&'static str> {
    if aspect == 0 { vec![] } else { vec!["-aspect:v", ASPECTS[aspect]] }
}

/// Escala pra altura `h` respeitando a proporção (1440: 4:3 → 1920, 16:9 → 2560) e fixa 59,94fps.
fn scale(h: u32) -> String {
    let dar = dar();
    format!("scale='trunc({h}*{dar}/2)*2':{h}:flags=lanczos,setsar=1,fps=60000/1001")
}

const BWDIF: &str = "bwdif=mode=send_field:deint=all";
/// Caixinha "Deblocking": suaviza os quadradinhos do MPEG-2 de DVD com pouco bitrate.
static DEBLOCK: AtomicBool = AtomicBool::new(false);

/// Desentrelaçamento entrelaçado na placa de vídeo. CUDA só com o NVENC: os quadros vão da placa direto
/// pro encoder. Vulkan serve pra qualquer placa e devolve os quadros pra CPU antes do encoder.
/// (nome, args antes do -i, filtro completo, quadros terminam em CUDA)
fn gpu_deint(enc: &str, h: u32, tail: &str) -> Vec<(&'static str, &'static [&'static str], String, bool)> {
    let w = format!("w='trunc({h}*{}/2)*2':h={h}", dar());
    let mut v = Vec::new();
    if enc == "NVIDIA" {
        let f = format!("hwupload_cuda,bwdif_cuda=mode=send_field:deint=all,scale_cuda={w}:interp_algo=lanczos,setsar=1,fps=60000/1001");
        v.push(("CUDA", &["-init_hw_device", "cuda=gpu", "-filter_hw_device", "gpu"][..], f, true));
    }
    // VAAPI já usa o próprio dispositivo pro hwupload do encoder; misturar com Vulkan não dá
    if enc != "VAAPI" {
        let f = format!("format=yuv420p,hwupload,bwdif_vulkan=mode=send_field:deint=all,scale_vulkan={w},hwdownload,format=yuv420p,setsar=1,fps=60000/1001{tail}");
        v.push(("Vulkan", &["-init_hw_device", "vulkan=vk", "-filter_hw_device", "vk"][..], f, false));
    }
    v
}

/// Sem `-pix_fmt yuv420p`: com quadros CUDA o ffmpeg tentaria converter na CPU e falharia.
fn without_pix_fmt(args: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if a == "-pix_fmt" {
            it.next();
        } else {
            out.push(a);
        }
    }
    out
}

/// Os bitrates da tabela ENCODERS são pra 1440p; escala na mesma proporção da recomendação do YouTube.
fn scale_rates(args: &[&str], yt_mbps: f64) -> Vec<String> {
    let f = yt_mbps / 24.0;
    args.iter()
        .map(|a| match a.strip_suffix('M').and_then(|n| n.parse::<f64>().ok()) {
            Some(m) => format!("{}k", (m * f * 1000.0).round()),
            None => a.to_string(),
        })
        .collect()
}

const CODECS: [&str; 3] = ["H.264", "H.265", "AV1"];
/// Codec escolhido na janela (índice em CODECS).
static CODEC: AtomicUsize = AtomicUsize::new(0);

/// (codec, nome, args antes do -i, sufixo do filtro, args do encoder)
type Enc = (usize, &'static str, &'static [&'static str], &'static str, &'static [&'static str]);
const VAAPI: &[&str] = &["-vaapi_device", "/dev/dri/renderD128"];
const UP: &str = ",format=nv12,hwupload";
// Placa de vídeo primeiro: em PC comum é bem mais rápido que a CPU; a CPU no fim de cada codec sempre funciona.
// Teto de 30 Mbps: um pouco acima dos 24 Mbps que o YouTube recomenda pra 1440p60; sem ele o chuvisco
// de gravação analógica passa de 50 Mbps. Onde o modo de qualidade fixa ignora teto, usa VBR com média
// 24 Mbps (H.264) ou 16 Mbps (H.265/AV1, que comprimem melhor) e teto 30.
const ENCODERS: &[Enc] = &[
    (0, "NVIDIA", &[], "", &["-c:v", "h264_nvenc", "-preset", "p4", "-rc", "vbr", "-cq", "19", "-b:v", "0", "-maxrate", "30M", "-bufsize", "60M", "-pix_fmt", "yuv420p"]),
    (0, "Intel", &[], "", &["-c:v", "h264_qsv", "-preset", "faster", "-b:v", "24M", "-maxrate", "30M", "-bufsize", "60M", "-pix_fmt", "nv12"]),
    (0, "AMD", &[], "", &["-c:v", "h264_amf", "-quality", "speed", "-rc", "vbr_peak", "-b:v", "24M", "-maxrate", "30M", "-bufsize", "60M", "-pix_fmt", "yuv420p"]),
    (0, "Apple", &[], "", &["-c:v", "h264_videotoolbox", "-b:v", "24M", "-pix_fmt", "yuv420p"]),
    (0, "VAAPI", VAAPI, UP, &["-c:v", "h264_vaapi", "-rc_mode", "VBR", "-b:v", "24M", "-maxrate", "30M", "-bufsize", "60M"]),
    (0, "CPU", &[], "", &["-c:v", "libx264", "-preset", "veryfast", "-crf", "18", "-maxrate", "30M", "-bufsize", "60M", "-pix_fmt", "yuv420p"]),
    // hvc1: tag que Apple/QuickTime exigem pra tocar HEVC em MP4
    (1, "NVIDIA", &[], "", &["-c:v", "hevc_nvenc", "-preset", "p4", "-rc", "vbr", "-cq", "25", "-b:v", "0", "-maxrate", "30M", "-bufsize", "60M", "-pix_fmt", "yuv420p", "-tag:v", "hvc1"]),
    (1, "Intel", &[], "", &["-c:v", "hevc_qsv", "-preset", "faster", "-b:v", "16M", "-maxrate", "30M", "-bufsize", "60M", "-pix_fmt", "nv12", "-tag:v", "hvc1"]),
    (1, "AMD", &[], "", &["-c:v", "hevc_amf", "-quality", "speed", "-rc", "vbr_peak", "-b:v", "16M", "-maxrate", "30M", "-bufsize", "60M", "-pix_fmt", "yuv420p", "-tag:v", "hvc1"]),
    (1, "Apple", &[], "", &["-c:v", "hevc_videotoolbox", "-b:v", "16M", "-pix_fmt", "yuv420p", "-tag:v", "hvc1"]),
    (1, "VAAPI", VAAPI, UP, &["-c:v", "hevc_vaapi", "-rc_mode", "VBR", "-b:v", "16M", "-maxrate", "30M", "-bufsize", "60M", "-tag:v", "hvc1"]),
    (1, "CPU", &[], "", &["-c:v", "libx265", "-preset", "ultrafast", "-crf", "20", "-maxrate", "30M", "-bufsize", "60M", "-pix_fmt", "yuv420p", "-tag:v", "hvc1"]),
    // AV1 por hardware só em placas novas (RTX 40+, Arc, RX 7000); nas outras cai no SVT-AV1
    (2, "NVIDIA", &[], "", &["-c:v", "av1_nvenc", "-preset", "p4", "-rc", "vbr", "-cq", "28", "-b:v", "0", "-maxrate", "30M", "-bufsize", "60M", "-pix_fmt", "yuv420p"]),
    (2, "Intel", &[], "", &["-c:v", "av1_qsv", "-preset", "faster", "-b:v", "16M", "-maxrate", "30M", "-bufsize", "60M", "-pix_fmt", "nv12"]),
    (2, "AMD", &[], "", &["-c:v", "av1_amf", "-quality", "speed", "-rc", "vbr_peak", "-b:v", "16M", "-maxrate", "30M", "-bufsize", "60M", "-pix_fmt", "yuv420p"]),
    (2, "VAAPI", VAAPI, UP, &["-c:v", "av1_vaapi", "-rc_mode", "VBR", "-b:v", "16M", "-maxrate", "30M", "-bufsize", "60M"]),
    (2, "CPU", &[], "", &["-c:v", "libsvtav1", "-preset", "10", "-crf", "30", "-maxrate", "30M", "-bufsize", "60M", "-pix_fmt", "yuv420p"]),
];

/// Encoders que fazem sentido neste sistema; "Automático" testa na ordem e cai na CPU.
fn encoder_names() -> Vec<&'static str> {
    ["Automático", "NVIDIA", "Intel", "AMD", "Apple", "VAAPI", "CPU"]
        .into_iter()
        .filter(|n| match *n {
            "Apple" => cfg!(target_os = "macos"),
            "VAAPI" => cfg!(target_os = "linux"),
            _ => true,
        })
        .collect()
}
/// Encoder escolhido na janela.
static ENC_CHOICE: Mutex<&str> = Mutex::new("Automático");
/// Pasta escolhida em "Salvar em"; None = ao lado do original.
static OUT_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Logo por cima do vídeo. Tamanho = altura do logo / altura do vídeo; x, y = posição de 0 (esquerda/topo) a 1.
#[derive(Clone, Debug, PartialEq)]
struct Watermark {
    /// Cópia da última imagem escolhida (pasta de configuração): fica guardada mesmo desligada.
    path: Option<PathBuf>,
    on: bool,
    size: f64,
    opacity: f64,
    x: f64,
    y: f64,
}
static WM: Mutex<Watermark> = Mutex::new(Watermark { path: None, on: false, size: 0.12, opacity: 0.8, x: 0.97, y: 0.04 });

/// filter_complex com o logo: entrada 0 = DVD (passa por `main`), entrada 1 = imagem. `tail` é o fim exigido pelo encoder.
fn wm_graph(main: &str, tail: &str, h: u32, wm: &Watermark) -> String {
    let lh = ((h as f64 * wm.size) as u32).max(2);
    format!(
        "[0:v:0]{main}[v0];[1:v]format=rgba,scale=-1:{lh},colorchannelmixer=aa={:.2}[wm];[v0][wm]overlay=x=(main_w-overlay_w)*{:.4}:y=(main_h-overlay_h)*{:.4}{tail}[vout]",
        wm.opacity, wm.x, wm.y
    )
}

/// Teste de 0,2 s: o encoder consegue gerar 1440p60 nesta máquina?
fn works((_, _, pre, tail, args): &Enc) -> bool {
    tool("ffmpeg")
        .args(["-v", "error", "-nostdin"])
        .args(*pre)
        .args(["-f", "lavfi", "-i", "color=s=2560x1440:r=60000/1001:d=0.2", "-vf", &format!("format=yuv420p{tail}")])
        .args(*args)
        .args(["-f", "null", "-"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Teste rápido da cadeia de filtros acelerada + encoder com um vídeo entrelaçado sintético de DVD.
fn works_with(dpre: &[&str], pre: &[&str], filter: &str, enc_args: &[String], cuda: bool) -> bool {
    let enc_args = if cuda { without_pix_fmt(enc_args.to_vec()) } else { enc_args.to_vec() };
    tool("ffmpeg")
        .args(["-v", "error", "-nostdin"])
        .args(dpre)
        .args(pre)
        .args(["-f", "lavfi", "-i", "testsrc2=s=720x480:r=30000/1001:d=0.3,setsar=8/9,setfield=tff", "-vf", filter])
        .args(&enc_args)
        .args(["-f", "null", "-"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Automático: primeiro que funciona, senão CPU. Escolha manual: esse ou erro (não troca escondido).
fn pick_encoder(codec: usize, choice: &str) -> Result<&'static Enc, String> {
    let mut of_codec = ENCODERS.iter().filter(|e| e.0 == codec);
    if choice == "Automático" {
        let cpu = of_codec.clone().last().unwrap();
        return Ok(of_codec.find(|e| works(e)).unwrap_or(cpu));
    }
    of_codec
        .find(|e| e.1 == choice)
        .filter(|e| works(e))
        .ok_or_else(|| format!("O encoder {choice} não funciona neste PC com {}.\nEscolha outro encoder ou Automático.", CODECS[codec]))
}

#[derive(Default)]
struct State {
    msg: String,
    progress: f64,
    running: bool,
    output: Option<PathBuf>,
    log: String,
    /// Títulos (número, segundos) da fonte escolhida, lidos em segundo plano ao escolher.
    titles: Option<(PathBuf, Vec<(u32, f64)>)>,
    /// Versão nova encontrada na checagem de atualização.
    update: Option<String>,
}

type Shared = (Arc<Mutex<State>>, Arc<AtomicBool>);

fn start(input: PathBuf, pick: Pick, (state, cancel): &Shared) {
    let mut s = state.lock().unwrap();
    if s.running {
        return;
    }
    cancel.store(false, Ordering::SeqCst);
    *s = State { msg: "Lendo o DVD…".into(), running: true, titles: s.titles.take(), ..Default::default() };
    drop(s);
    let (state, cancel) = (state.clone(), cancel.clone());
    std::thread::spawn(move || {
        let result = run(&input, pick, &state, &cancel);
        let mut s = state.lock().unwrap();
        s.running = false;
        match result {
            Ok(out) => {
                s.progress = 1.0;
                s.msg = format!("Pronto! Salvo em:\n{}", out.display());
                s.output = Some(out);
            }
            Err(e) => s.msg = e,
        }
        let line = format!("{}\n", s.msg);
        s.log.push_str(&line);
        app::awake();
    });
}

fn log(state: &Mutex<State>, line: &str) {
    let mut s = state.lock().unwrap();
    s.log.push_str(line);
    s.log.push('\n');
    app::awake();
}

/// "faltam ~1h05" / "faltam ~12 min" / "falta menos de 1 min"
fn eta(secs: f64) -> String {
    let min = (secs / 60.0).round() as u64;
    match min {
        0 => "falta menos de 1 min".into(),
        1..60 => format!("faltam ~{min} min"),
        _ => format!("faltam ~{}h{:02}", min / 60, min % 60),
    }
}

/// "~850 MB" / "~2,3 GB"
fn size(bytes: f64) -> String {
    let mb = bytes / 1e6;
    if mb < 1000.0 { format!("~{mb:.0} MB") } else { format!("~{:.1} GB", mb / 1000.0).replace('.', ",") }
}

fn set(state: &Mutex<State>, msg: String, progress: f64) {
    let mut s = state.lock().unwrap();
    s.msg = msg;
    s.progress = progress;
    app::awake();
}

/// Caminho a partir do que o arrastar entrega: uma URI file:// (Linux) ou caminho puro, um por linha.
fn dropped_path(text: &str) -> Option<PathBuf> {
    let line = text.lines().next()?.trim();
    let raw = line.strip_prefix("file://").unwrap_or(line).as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let hex = raw.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        match (raw[i], hex) {
            (b'%', Some(b)) => (out.push(b), i += 3),
            (c, _) => (out.push(c), i += 1),
        };
    }
    (!out.is_empty()).then(|| PathBuf::from(String::from_utf8_lossy(&out).into_owned()))
}

/// ffmpeg que vem junto (embutido no exe do Windows, ao lado do app nos outros); senão o do PATH.
fn tool(name: &str) -> Command {
    #[cfg(feature = "embed-ffmpeg")]
    let bundled = if name == "dvd2mkv" { embedded(name, include_bytes!(env!("DVD2MP4_DVD2MKV"))) } else { embedded(name, include_bytes!(env!("DVD2MP4_FFMPEG"))) };
    #[cfg(not(feature = "embed-ffmpeg"))]
    let bundled = std::env::current_exe()
        .ok()
        .and_then(|e| Some(e.parent()?.join(name).with_extension(std::env::consts::EXE_EXTENSION)))
        .filter(|p| p.exists());
    quiet(bundled.map_or(name.into(), PathBuf::into_os_string))
}

/// Command sem janela de console no Windows.
fn quiet(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000); // CREATE_NO_WINDOW
    cmd
}

const RELEASES: &str = "https://github.com/Samuelzin-jgs/dvd2mp4/releases";

/// Arquivo instalado e o nome dele na release. None = build local (cargo run): nunca se atualiza.
fn install_target() -> Option<(PathBuf, String)> {
    let arch = if std::env::consts::ARCH == "aarch64" { "arm64" } else { "x86_64" };
    if cfg!(target_os = "linux") {
        Some((std::env::var_os("APPIMAGE")?.into(), format!("dvd2mp4-linux-{arch}.AppImage")))
    } else if cfg!(windows) {
        cfg!(feature = "embed-ffmpeg").then_some(())?;
        Some((std::env::current_exe().ok()?, format!("dvd2mp4-windows-{arch}.exe")))
    } else {
        let exe = std::env::current_exe().ok()?; // X.app/Contents/MacOS/dvd2mp4
        let app = exe.ancestors().nth(3).filter(|a| a.extension().is_some_and(|e| e == "app"))?;
        Some((app.to_path_buf(), format!("dvd2mp4-macos-{arch}.dmg")))
    }
}

/// Versão da última release, pelo redirecionamento de /releases/latest (sem API, sem limite de acesso).
/// curl vem no Windows 10+, no macOS e no Linux.
fn latest_version() -> Option<String> {
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let out = quiet("curl").args(["-sS", "--max-time", "10", "-o", null, "-w", "%{redirect_url}", &format!("{RELEASES}/latest")]).output().ok()?;
    Some(String::from_utf8(out.stdout).ok()?.rsplit_once("/tag/v")?.1.trim().to_string()).filter(|v| !v.is_empty())
}

fn newer(latest: &str, current: &str) -> bool {
    let v = |s: &str| s.split('.').map(|n| n.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    v(latest) > v(current)
}

/// Baixa a release, troca o app instalado e abre a versão nova. Só volta se der erro.
fn update(target: &Path, asset: &str, version: &str) -> Result<(), String> {
    let tmp = target.with_extension("download"); // na mesma pasta: a troca é um rename
    let ok = quiet("curl").args(["-fsSL", "--max-time", "900", "-o"]).arg(&tmp).arg(format!("{RELEASES}/download/v{version}/{asset}")).status();
    if !ok.is_ok_and(|s| s.success()) {
        std::fs::remove_file(&tmp).ok();
        return Err("Não consegui baixar a atualização. Tente de novo mais tarde.".into());
    }
    let fail = |e: std::io::Error| format!("Não consegui instalar a atualização em {}:\n{e}", target.display());
    if cfg!(target_os = "macos") {
        // monta o .dmg sem abrir janela, copia o .app de dentro pra perto do instalado e troca
        let (mnt, new) = (target.with_extension("mnt"), target.with_extension("new"));
        std::fs::remove_dir_all(&new).ok();
        let attached = Command::new("hdiutil").args(["attach", "-nobrowse", "-readonly", "-noautoopen", "-mountpoint"]).arg(&mnt).arg(&tmp).status().is_ok_and(|s| s.success());
        let src = attached.then(|| std::fs::read_dir(&mnt).ok()?.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|e| e == "app"))).flatten();
        let copied = src.is_some_and(|a| Command::new("ditto").arg(a).arg(&new).status().is_ok_and(|s| s.success()));
        if attached {
            Command::new("hdiutil").args(["detach", "-quiet"]).arg(&mnt).status().ok();
        }
        std::fs::remove_file(&tmp).ok();
        if !copied {
            std::fs::remove_dir_all(&new).ok();
            return Err("A atualização baixada veio corrompida.".into());
        }
        let old = target.with_extension("old");
        std::fs::remove_dir_all(&old).ok();
        std::fs::rename(target, &old).map_err(fail)?;
        if let Err(e) = std::fs::rename(&new, target) {
            std::fs::rename(&old, target).ok(); // devolve o app antigo
            return Err(fail(e));
        }
        std::fs::remove_dir_all(&old).ok();
        Command::new("open").arg("-n").arg(target).spawn().map_err(fail)?;
    } else {
        #[cfg(unix)]
        std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o755)).map_err(fail)?;
        // Windows não deixa sobrescrever o exe aberto, mas deixa renomear; o .old é apagado na próxima abertura
        let old = target.with_extension("old.exe");
        if cfg!(windows) {
            std::fs::remove_file(&old).ok();
            std::fs::rename(target, &old).map_err(fail)?;
        }
        if let Err(e) = std::fs::rename(&tmp, target) {
            std::fs::rename(&old, target).ok();
            return Err(fail(e));
        }
        Command::new(target).spawn().map_err(fail)?;
    }
    std::process::exit(0);
}

/// exe portátil do Windows: os dois ffmpeg vão dentro e são extraídos uma vez pra %LOCALAPPDATA%\dvd2mp4.
#[cfg(feature = "embed-ffmpeg")]
fn embedded(name: &str, bytes: &[u8]) -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("dvd2mp4");
    // nome com versão+tamanho: release nova extrai o ffmpeg novo
    let exe = dir.join(format!("{name}-{}-{}.exe", env!("CARGO_PKG_VERSION"), bytes.len()));
    if std::fs::metadata(&exe).map(|m| m.len()).ok() != Some(bytes.len() as u64) {
        std::fs::create_dir_all(&dir).ok()?;
        let tmp = exe.with_extension("tmp"); // rename atômico: nunca fica um exe pela metade
        std::fs::write(&tmp, bytes).ok()?;
        std::fs::rename(&tmp, &exe).ok()?;
        // versões antigas do ffmpeg extraído (~180 MB cada) ficariam acumulando a cada atualização
        for old in std::fs::read_dir(&dir).ok()?.flatten().map(|e| e.path()) {
            if old != exe && old.file_name().is_some_and(|n| n.to_string_lossy().starts_with(&format!("{name}-"))) {
                std::fs::remove_file(old).ok();
            }
        }
    }
    Some(exe)
}

/// Duração (s) de um título, ou None se o título não existe.
/// `preindex` lê o título inteiro: duração exata mesmo quando o IFO do DVD mente (ex.: 631 s num título de 762 s).
fn title_duration(input: &Path, title: u32, preindex: bool) -> Option<f64> {
    // ffmpeg sem saída sempre "falha"; o que importa é a linha Duration (ausente se o título não existe).
    // Sem ffprobe: o exe do Windows embute um binário só.
    let mut cmd = tool("ffmpeg");
    cmd.args(["-hide_banner", "-nostdin"]);
    if !is_video_file(input) {
        cmd.args(["-preindex", if preindex { "1" } else { "0" }]);
    }
    let out = cmd.args(src_args(input, title)).arg("-i").arg(input).output().ok()?;
    parse_duration(&String::from_utf8_lossy(&out.stderr))
}

/// MKV/VOB/MPG solto (ex.: DVD remuxado pelo MakeMKV) é lido direto, como um título só; ISO, pasta e leitor vão pelo dvdvideo.
fn is_video_file(p: &Path) -> bool {
    p.is_file() && !p.extension().is_some_and(|e| e.eq_ignore_ascii_case("iso"))
}

/// Args antes do -i que escolhem o título.
fn src_args(input: &Path, title: u32) -> Vec<String> {
    if is_video_file(input) { vec![] } else { vec!["-f".into(), "dvdvideo".into(), "-title".into(), title.to_string()] }
}

/// "  Duration: 00:12:41.76, start: ..." → 761.76
fn parse_duration(log: &str) -> Option<f64> {
    let t = log.split("Duration: ").nth(1)?.split(',').next()?;
    let mut p = t.split(':').map(|x| x.parse::<f64>().ok());
    let (h, m, s) = (p.next()??, p.next()??, p.next()??);
    Some(h * 3600.0 + m * 60.0 + s)
}

/// Primeiro número depois de `key` em `text`.
fn num_after(text: &str, key: &str) -> f64 {
    text.rsplit_once(key)
        .and_then(|(_, rest)| rest.split_whitespace().next()?.parse().ok())
        .unwrap_or(0.0)
}

/// Tipo de gravação: nome, filtro do ffmpeg que resolve e campo que vem primeiro (None = não deu pra saber).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Kind {
    name: &'static str,
    filter: &'static str,
    order: Option<&'static str>,
}

/// Classifica pelo relatório do idet. Na dúvida, entrelaçado: desentrelaçar à toa só amacia,
/// não desentrelaçar deixa pente na imagem.
fn classify(idet: &str) -> Kind {
    let multi = idet.rsplit_once("Multi frame detection:").map_or("", |x| x.1);
    let (tff, bff, prog) = (num_after(multi, "TFF:"), num_after(multi, "BFF:"), num_after(multi, "Progressive:"));
    let rep = idet.rsplit_once("Repeated Fields:").map_or("", |x| x.1);
    let (nei, top, bot) = (num_after(rep, "Neither:"), num_after(rep, "Top:"), num_after(rep, "Bottom:"));
    let inter = (tff + bff) / (tff + bff + prog).max(1.0);
    let repeated = (top + bot) / (nei + top + bot).max(1.0);
    let order = if tff > bff * 2.0 { Some("tff") } else if bff > tff * 2.0 { Some("bff") } else { None };
    let (name, filter) = if (0.15..0.6).contains(&repeated) {
        // 3:2 pulldown: 2 de cada 5 quadros repetem um campo (~40%)
        // send_frame: no modo padrão o bwdif declara o dobro da taxa e o vídeo sai com metade da duração
        ("filme telecinado (3:2)", "fieldmatch,bwdif=mode=send_frame:deint=interlaced,decimate")
    } else if tff + bff + prog > 0.0 && inter < 0.03 {
        ("progressivo", "null")
    } else {
        ("entrelaçado", BWDIF)
    };
    Kind { name, filter, order }
}

/// Roda o idet numa amostra do meio do título.
fn detect(input: &Path, title: u32, duration: f64) -> Kind {
    let start = (duration * 0.3).min(300.0);
    let out = tool("ffmpeg")
        .args(["-hide_banner", "-nostdin"])
        .args(src_args(input, title))
        .arg("-i")
        .arg(input)
        .args(["-map", "0:v:0", "-vf", &format!("trim=start={start},idet"), "-frames:v", "2000", "-f", "null", "-"])
        .output();
    classify(&out.map(|o| String::from_utf8_lossy(&o.stderr).into_owned()).unwrap_or_default())
}

/// O filme costuma ser o título mais longo; o título 1 às vezes é só uma vinheta.
fn list_titles(input: &Path) -> Vec<(u32, f64)> {
    if is_video_file(input) {
        return title_duration(input, 1, false).map(|d| vec![(1, d)]).unwrap_or_default();
    }
    // ISO/pasta: 8 ffmpeg de cada vez (22 títulos: 13 s → ~2 s); leitor físico: um por vez, senão a cabeça fica pulando
    let batch = if input.starts_with("/dev") { 1 } else { 8 };
    let mut all: Vec<(u32, f64)> = Vec::new();
    'probe: for start in (1..=99u32).step_by(batch) {
        let ts: Vec<u32> = (start..(start + batch as u32).min(100)).collect();
        for (&t, d) in ts.iter().zip(par(&ts, batch, |t| title_duration(input, t, false))) {
            match d {
                Some(d) => all.push((t, d)),
                None => break 'probe, // títulos são numerados sem buracos
            }
        }
    }
    // quadro só dos que têm outro título com a mesma duração
    let twins: Vec<(u32, f64)> = all.iter().filter(|a| all.iter().any(|b| b.0 != a.0 && (b.1 - a.1).abs() < 0.5)).copied().collect();
    let ids: Vec<u32> = twins.iter().map(|x| x.0).collect();
    let hashes: Vec<Option<String>> = par(&ids, batch, |t| frame_md5(input, t, twins.iter().find(|x| x.0 == t).unwrap().1));
    let hashes: std::collections::HashMap<u32, Option<String>> = ids.into_iter().zip(hashes).collect();
    unique_titles(&all, |t, _| hashes.get(&t).cloned().flatten())
}

/// `f` pra cada item, `batch` threads de cada vez, resultados na ordem.
fn par<T: Send>(items: &[u32], batch: usize, f: impl Fn(u32) -> T + Sync) -> Vec<T> {
    let f = &f;
    items.chunks(batch).flat_map(|c| std::thread::scope(|s| c.iter().map(|&t| s.spawn(move || f(t))).collect::<Vec<_>>().into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>())).collect()
}

/// Alguns DVDs (gravadores, menus "assistir tudo") têm títulos que apontam pro mesmo conteúdo.
/// Mesma duração + mesmo quadro = cópia; fica o primeiro. Só compara quadros quando a duração bate.
fn unique_titles(titles: &[(u32, f64)], mut hash: impl FnMut(u32, f64) -> Option<String>) -> Vec<(u32, f64)> {
    let mut seen: Vec<(u32, f64)> = Vec::new();
    let mut hashes = std::collections::HashMap::new();
    let mut h = |t: u32, d: f64| hashes.entry(t).or_insert_with(|| hash(t, d)).clone();
    for &(t, d) in titles {
        let twins: Vec<_> = seen.iter().filter(|s| (s.1 - d).abs() < 0.5).copied().collect();
        let copy = twins.iter().any(|&(st, sd)| h(t, d).is_some_and(|a| Some(a) == h(st, sd)));
        if !copy {
            seen.push((t, d));
        }
    }
    seen
}

/// MD5 de um quadro do meio do título (sem decodificar o resto).
fn frame_md5(input: &Path, title: u32, dur: f64) -> Option<String> {
    let out = tool("ffmpeg")
        .args(["-v", "error", "-nostdin"])
        .args(src_args(input, title))
        .args(["-ss", &format!("{:.1}", (dur * 0.4).min(60.0)), "-i"])
        .arg(input)
        .args(["-map", "0:v:0", "-frames:v", "1", "-f", "md5", "-"])
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|m| m.starts_with("MD5="))
}

/// Item da caixa "Título" → o que converter (depois dos títulos vêm "todos juntos" e "todos separados").
fn pick_from(titles: &[(u32, f64)], idx: i32) -> Option<Pick> {
    let i = usize::try_from(idx).ok()?;
    match i.checked_sub(titles.len()) {
        None => Some(Pick::One(titles[i].0)),
        Some(0) => Some(Pick::Joined(real_titles(titles))),
        Some(1) => Some(Pick::Each(real_titles(titles))),
        _ => None,
    }
}

/// Índice do título mais longo (o filme/programa principal, escolhido por padrão).
fn longest(titles: &[(u32, f64)]) -> usize {
    (0..titles.len()).max_by(|&a, &b| titles[a].1.total_cmp(&titles[b].1)).unwrap_or(0)
}

/// 607.5 → "10:07", 5653.5 → "1:34:13"
fn clock(secs: f64) -> String {
    let s = secs as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// 607.5 → "10:07,50"
pub fn clock_ms(secs: f64) -> String {
    let c = (secs * 100.0).round() as u64;
    format!("{},{:02}", clock((c / 100) as f64), c % 100)
}

fn output_path(input: &Path, suffix: &str, ext: &str, dest: Option<&Path>) -> PathBuf {
    let (dir, name) = if input.starts_with("/dev") {
        let videos = dirs_videos();
        (videos, "DVD".to_string())
    } else {
        // pasta VIDEO_TS → usa o nome da pasta de cima
        let base = if input.file_name().is_some_and(|n| n.eq_ignore_ascii_case("VIDEO_TS")) {
            input.parent().unwrap_or(input)
        } else {
            input
        };
        let name = base.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or("DVD".into());
        (base.parent().map(Path::to_path_buf).unwrap_or_default(), name)
    };
    let dir = dest.map(Path::to_path_buf).unwrap_or(dir);
    let mut out = dir.join(format!("{name}{suffix}.{ext}"));
    let mut n = 1;
    while out.exists() {
        n += 1;
        out = dir.join(format!("{name}{suffix} ({n}).{ext}"));
    }
    out
}

fn dirs_videos() -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    // xdg-user-dir devolve "Vídeos" num sistema em português
    Command::new("xdg-user-dir")
        .arg("VIDEOS")
        .output()
        .ok()
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
        .filter(|p| p.is_dir() && *p != home)
        .unwrap_or(home)
}

/// O que converter: um título, todos juntos num vídeo, ou todos em vídeos separados.
#[derive(Clone, Debug, PartialEq)]
enum Pick {
    One(u32),
    Joined(Vec<u32>),
    Each(Vec<u32>),
}

/// Títulos que entram no "Todos": sem os de menos de 5 s (menu/tela preta de gravador).
fn real_titles(titles: &[(u32, f64)]) -> Vec<u32> {
    let v: Vec<u32> = titles.iter().filter(|t| t.1 >= 5.0).map(|t| t.0).collect();
    if v.is_empty() { titles.iter().map(|t| t.0).collect() } else { v }
}

/// Trechos marcados no preview: valem só pro título em que foram marcados.
#[derive(Default)]
pub struct Cuts {
    source: Option<(PathBuf, u32)>,
    /// (início, fim) em segundos, em ordem e sem sobreposição
    spans: Vec<(f64, f64)>,
    /// corta nos keyframes e copia o vídeo original, sem reconverter
    copy: bool,
}
static CUTS: Mutex<Cuts> = Mutex::new(Cuts { source: None, spans: Vec::new(), copy: false });

/// Trechos marcados desse título (vazio = o título inteiro).
fn cuts_of(input: &Path, title: u32) -> Vec<(f64, f64)> {
    let c = CUTS.lock().unwrap();
    if c.source.as_ref().is_some_and(|(p, t)| p == input && *t == title) { c.spans.clone() } else { vec![] }
}

/// Progresso somado de todas as partes de uma conversão.
struct Job {
    started: std::time::Instant,
    done: f64,  // segundos de vídeo das partes já prontas
    total: f64, // segundos de vídeo de tudo
    bytes: f64, // tamanho das partes já prontas
}

fn run(input: &Path, pick: Pick, state: &Mutex<State>, cancel: &AtomicBool) -> Result<PathBuf, String> {
    let fmt = FMT.load(Ordering::SeqCst);
    if CODECS[CODEC.load(Ordering::SeqCst)] == "AV1" && FORMATS[fmt] == "MOV" {
        return Err("AV1 não funciona em MOV.\nEscolha MP4 ou MKV, ou outro codec.".into());
    }
    log(state, &format!("Entrada: {}", input.display()));
    let (titles, joined, each) = match pick {
        Pick::One(t) => (vec![t], false, false),
        Pick::Joined(v) => (v, true, false),
        Pick::Each(v) => (v, false, true),
    };
    let unreadable = "Não consegui ler isso como DVD.\nUse uma ISO de DVD, uma pasta VIDEO_TS, um MKV do DVD ou um disco no leitor.";
    let mut durs = Vec::new();
    for &t in &titles {
        let d = title_duration(input, t, false).ok_or(unreadable)?;
        // no leitor físico o preindex leria o disco inteiro (minutos); em ISO/pasta custa menos de 1 s
        durs.push(if input.starts_with("/dev") { d } else { title_duration(input, t, true).unwrap_or(d) });
    }
    // cada título inteiro, ou os trechos marcados dele
    let copy = CUTS.lock().unwrap().copy;
    let mut parts: Vec<(u32, f64, Span, f64)> = Vec::new(); // (título, duração do título, trecho, duração do trecho)
    let mut cut = false;
    for (&t, &d) in titles.iter().zip(&durs) {
        let spans = cuts_of(input, t);
        cut |= !spans.is_empty();
        if spans.is_empty() {
            parts.push((t, d, Span { start: 0.0, len: None }, d));
        }
        parts.extend(spans.iter().map(|&(a, b)| (t, d, Span { start: a, len: Some(b - a) }, b - a)));
    }
    if cut && each {
        return Err("Os trechos marcados valem para um título só.\nEscolha o título na caixa, ou apague os trechos.".into());
    }
    let copy = copy && cut;
    // a cópia guarda o MPEG-2 original, que só o MKV aceita com qualquer áudio de DVD
    let ext = if copy { "mkv".into() } else { FORMATS[fmt].to_lowercase() };
    let joined = joined || parts.len() > 1 && !each;
    let dest = OUT_DIR.lock().unwrap().clone();
    let final_out = output_path(input, if cut { " - corte" } else { "" }, &ext, dest.as_deref());
    let mut job = Job { started: std::time::Instant::now(), done: 0.0, total: parts.iter().map(|p| p.3).sum(), bytes: 0.0 };
    if cut {
        log(state, &format!("Trechos: {}, total {}", parts.len(), clock_ms(job.total)));
    }
    let n = parts.len();
    let mut outs: Vec<PathBuf> = Vec::new();
    let mut kinds: std::collections::HashMap<u32, Kind> = Default::default();
    for (i, &(t, whole, span, d)) in parts.iter().enumerate() {
        let out = if each {
            output_path(input, &format!(" - título {t}"), &ext, dest.as_deref())
        } else if joined && n > 1 {
            final_out.with_file_name(format!(".dvd2mp4 parte {} - {}", i + 1, final_out.file_name().unwrap().to_string_lossy()))
        } else {
            final_out.clone()
        };
        let label = match (cut, n > 1) {
            (true, true) => format!("trecho {} de {n}", i + 1),
            (true, false) => "trecho".into(),
            (false, true) => format!("título {t}, {} de {n}", i + 1),
            (false, false) => format!("título {t}"),
        };
        let result = if copy {
            copy_span(input, t, span, &out, &label, &job, state)
        } else {
            let kind = *kinds.entry(t).or_insert_with(|| {
                set(state, format!("Analisando o tipo de gravação ({label})…"), job.done / job.total);
                detect(input, t, whole)
            });
            convert(input, t, whole, kind, span, d, &out, &label, &job, state, cancel)
        };
        let result = if cancel.load(Ordering::SeqCst) { std::fs::remove_file(&out).ok(); Err("Cancelado.".into()) } else { result };
        if let Err(e) = result {
            if joined {
                outs.iter().for_each(|o| { std::fs::remove_file(o).ok(); });
            } else if !outs.is_empty() {
                return Err(format!("{e}\n({} vídeo(s) já prontos ficaram salvos)", outs.len()));
            }
            return Err(e);
        }
        job.done += d;
        job.bytes += std::fs::metadata(&out).map_or(0.0, |m| m.len() as f64);
        outs.push(out);
    }
    if joined && n > 1 {
        set(state, "Juntando as partes num vídeo só…".into(), 1.0);
        let r = concat(&outs, &final_out, state);
        outs.iter().for_each(|o| { std::fs::remove_file(o).ok(); });
        r?;
        return Ok(final_out);
    }
    Ok(outs.pop().unwrap())
}

/// Corte sem perda: começa no keyframe anterior ao ponto marcado e copia vídeo e áudio originais.
fn copy_span(input: &Path, title: u32, span: Span, out: &Path, label: &str, job: &Job, state: &Mutex<State>) -> Result<(), String> {
    set(state, format!("Copiando {label} sem reconverter…"), job.done / job.total);
    let mut cmd = tool("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]).args(src_args(input, title)).args(span.args(0.0)).arg("-i").arg(input);
    cmd.args(["-map", "0:v:0", "-map", "0:a:0?", "-c", "copy"]).args(aspect_args(ASPECT.load(Ordering::SeqCst))).arg(out);
    log(state, &format!("$ {cmd:?}"));
    let r = cmd.output().map_err(|e| e.to_string())?;
    let err = String::from_utf8_lossy(&r.stderr);
    err.lines().for_each(|l| log(state, l));
    if r.status.success() { Ok(()) } else {
        std::fs::remove_file(out).ok();
        Err(format!("Não consegui copiar o trecho:\n{}", err.lines().last().unwrap_or("")))
    }
}

/// Junta partes com os mesmos parâmetros de codificação sem reconverter (concat demuxer, -c copy).
fn concat(parts: &[PathBuf], out: &Path, state: &Mutex<State>) -> Result<(), String> {
    let list = out.with_file_name(".dvd2mp4-lista.txt");
    // nomes relativos à pasta da lista; aspas simples escapadas do jeito do ffmpeg
    let text: String = parts.iter().map(|p| format!("file '{}'\n", p.file_name().unwrap().to_string_lossy().replace('\'', "'\\''"))).collect();
    std::fs::write(&list, text).map_err(|e| e.to_string())?;
    let mp4 = !out.extension().is_some_and(|e| e == "mkv");
    let res = tool("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-f", "concat", "-safe", "0", "-i"])
        .arg(&list)
        .args(["-map", "0", "-c", "copy"])
        .args(if mp4 { &["-movflags", "+faststart"][..] } else { &[][..] })
        .arg(out)
        .output();
    std::fs::remove_file(&list).ok();
    let res = res.map_err(|e| e.to_string())?;
    let err = String::from_utf8_lossy(&res.stderr);
    err.lines().for_each(|l| log(state, l));
    if !res.status.success() {
        std::fs::remove_file(out).ok();
        return Err(format!("Não consegui juntar os títulos:\n{}", err.lines().last().unwrap_or("")));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn convert(input: &Path, title: u32, whole: f64, kind: Kind, span: Span, duration: f64, out: &Path, label: &str, job: &Job, state: &Mutex<State>, cancel: &AtomicBool) -> Result<(), String> {
    let (codec, fmt) = (CODEC.load(Ordering::SeqCst), FMT.load(Ordering::SeqCst));
    let Kind { name: kind_name, filter: deint, order } = kind;
    log(state, &format!("Título {title} ({}){}", clock(whole), span.len.map_or(String::new(), |l| format!(", trecho {} + {}", clock_ms(span.start), clock_ms(l)))));
    log(state, &format!("Tipo de gravação: {kind_name}, campo que vem primeiro: {}", match order { Some("tff") => "o de cima (TFF)", Some(_) => "o de baixo (BFF)", None => "não identificado" }));
    if deint == BWDIF && order.is_none() {
        log(state, "Aviso: não deu para identificar a ordem dos campos; usando a do arquivo (BWDIF) ou TFF (QTGMC).");
    }
    let choice = *ENC_CHOICE.lock().unwrap();
    let (_, enc, pre, tail, enc_args) = pick_encoder(codec, choice)?;
    log(state, &format!("Encoder: {} {enc}", CODECS[codec]));
    let (height, yt_mbps) = RESOLUTIONS[RES.load(Ordering::SeqCst)];
    let mut enc_args = scale_rates(enc_args, yt_mbps);
    log(state, &format!("Resolução: {height}p, proporção: {}", ASPECTS[ASPECT.load(Ordering::SeqCst)]));
    let plan = if motor::MODE.load(Ordering::SeqCst) == 1 || motor::NNEDI.load(Ordering::SeqCst) {
        let info = motor::video_info(input, title).ok_or("Não consegui ler o vídeo desse título.")?;
        motor::plan(&info, &kind, height).map(|p| (p, info))
    } else {
        None
    };
    // entrelaçado: tenta desentrelaçar na placa de vídeo; filme/progressivo e plano B ficam na CPU
    let wm = WM.lock().unwrap().clone();
    let logo = wm.path.clone().filter(|p| wm.on && p.is_file());
    let deblock = DEBLOCK.load(Ordering::SeqCst);
    // deblock depois do desentrelaçamento (no quadro entrelaçado misturaria os campos) e antes da escala:
    // as cadeias da placa fazem as duas coisas juntas, então com deblock fica tudo na CPU
    let gpu = if deint == BWDIF && !deblock && plan.is_none() {
        gpu_deint(enc, height, tail)
            .into_iter()
            // com logo, CUDA não: baixar os quadros pro overlay faz o NVENC recusar, e o overlay_cuda sai com 736 linhas e faixa verde
            .filter(|(_, _, _, cuda)| !(*cuda && logo.is_some()))
            .find(|(_, dpre, f, cuda)| works_with(dpre, pre, f, &enc_args, *cuda))
    } else {
        None
    };
    let (dname, dpre, filter) = match gpu {
        Some((n, dpre, f, cuda)) => {
            if cuda {
                enc_args = without_pix_fmt(enc_args);
            }
            (n, dpre, f)
        }
        None => ("CPU", &[][..], format!("{deint},{}{}{tail}", if deblock { "deblock," } else { "" }, scale(height))),
    };
    // com o motor, o vídeo chega pronto (NNEDI) ou só falta escalar; os quadros por segundo já são os finais
    let (dname, dpre, filter) = match &plan {
        None => (dname, dpre, filter),
        Some((p, _)) => {
            let (w, h) = p.out;
            let rate = if p.out_fps() < 48.0 { ",fps=60000/1001" } else { "" }; // filme e progressivo saem em 59,94 como sempre
            let cuda = format!("hwupload_cuda,scale_cuda=w={w}:h={h}:interp_algo=lanczos,setsar=1{rate}");
            let cuda_args: &[&str] = &["-init_hw_device", "cuda=gpu", "-filter_hw_device", "gpu"];
            if p.nnedi {
                ("motor", &[][..], format!("setsar=1{rate}{tail}"))
            } else if *enc == "NVIDIA" && logo.is_none() && works_with(cuda_args, pre, &cuda, &enc_args, true) {
                enc_args = without_pix_fmt(enc_args);
                ("motor + escala CUDA", cuda_args, cuda)
            } else {
                ("motor + escala na CPU", &[][..], format!("scale={w}:{h}:flags=lanczos,setsar=1{rate}{tail}"))
            }
        }
    };
    // o logo entra depois do desentrelaçamento/escala e antes do fim que o encoder pede (VAAPI: hwupload)
    let video = match &logo {
        Some(l) => {
            log(state, &format!("Marca d'água: {}", l.display()));
            let main = filter.strip_suffix(tail).unwrap_or(&filter);
            vec!["-i".into(), l.display().to_string(), "-filter_complex".into(), wm_graph(main, tail, height, &wm), "-map".into(), "[vout]".into()]
        }
        None => vec!["-map".into(), "0:v:0".into(), "-vf".into(), filter.clone()],
    };
    log(state, &format!("Desentrelaçamento/escala: {dname}{}", if deblock { " + deblocking" } else { "" }));
    let kind = format!("{kind_name}, {} {enc}, {height}p", CODECS[codec]);
    let mode = motor::MODES[motor::MODE.load(Ordering::SeqCst)];

    // ffmpeg que grava o arquivo; `engine`: o vídeo vem do motor pelo stdin e o áudio direto da fonte
    let encode = |engine: bool| {
        let mut cmd = tool("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "warning"]).args(if engine { &[][..] } else { &["-nostdin"][..] });
        cmd.args(["-nostats", "-progress", "pipe:1"]).args(dpre).args(*pre);
        let source: Vec<std::ffi::OsString> = src_args(input, title).into_iter().chain(span.args(0.0)).map(Into::into).chain(["-i".into(), input.into()]).collect();
        if engine {
            cmd.args(["-f", "yuv4mpegpipe", "-i", "pipe:0"]);
            // as entradas vêm antes das opções de saída: motor, logo (se houver), fonte do áudio
            let inputs = if logo.is_some() { 2 } else { 0 };
            cmd.args(&video[..inputs]).arg("-vn").args(&source).args(&video[inputs..]);
            cmd.args(["-map", if logo.is_some() { "2:a:0?" } else { "1:a:0?" }]);
        } else {
            cmd.args(&source).args(&video).args(["-map", "0:a:0?"]);
        }
        cmd.args(&enc_args)
            .args(["-c:a", "aac", "-b:a", "192k"])
            // os capítulos do DVD não batem mais com um vídeo cortado
            .args(if span.len.is_some() { &["-map_chapters", "-1"][..] } else { &[][..] })
            // faststart (índice no começo, toca antes de baixar tudo) só existe em MP4/MOV
            .args(if FORMATS[fmt] == "MKV" { &[][..] } else { &["-movflags", "+faststart"][..] })
            .arg("-y")
            .arg(out);
        cmd
    };
    let started = std::time::Instant::now();
    let go = |cmds: Vec<Command>| {
        set(state, format!("Convertendo {label} ({kind})…"), job.done / job.total);
        run_chain(cmds, duration, &format!("Convertendo {label} ({kind})…"), job, state, cancel)
    };
    let (result, report) = match &plan {
        None => (go(vec![encode(false)]), format!("{} | {dname}", if deint == BWDIF { "BWDIF, bob" } else { "sem desentrelaçar campos" })),
        Some((p, info)) => {
            log(state, &format!("Motor: {}", p.summary()));
            set(state, format!("Medindo a placa de vídeo e a CPU ({label})…"), job.done / job.total);
            let mut probe = p.probe(input, title, whole, cancel, &|l| log(state, l))?;
            let run = |probe: &motor::Probe| {
                let [dec, eng] = p.commands(input, title, span, probe).ok_or("O motor não foi encontrado.")?;
                go(vec![dec, eng, encode(true)])
            };
            let mut r = run(&probe);
            if let Err(e) = &r && probe.backend == "gpu" && !cancel.load(Ordering::SeqCst) {
                log(state, &format!("Aviso: a placa de vídeo falhou no meio do trabalho; refazendo na CPU. ({e})"));
                probe.backend = "cpu".into();
                probe.report += ", falhou no meio: refeito na CPU";
                r = run(&probe);
            }
            if r.as_ref().is_err_and(|e| e.starts_with(motor::CRASH)) && p.fix {
                log(state, motor::NO_FIX);
                probe.without_fix();
                r = run(&probe);
            }
            let factor = if p.nnedi { format!(" | NNEDI {}x{} → {}x{} ({:.2}x)", info.w, info.h, p.out.0, p.out.1, p.out.1 as f64 / info.h as f64) } else { String::new() };
            (r, format!("{} | {}{factor}", p.summary(), probe.report))
        }
    };
    let secs = started.elapsed().as_secs_f64();
    log(state, &format!("Tempo total: {secs:.0} s"));
    if result.is_err() || cancel.load(Ordering::SeqCst) {
        std::fs::remove_file(out).ok();
    } else {
        log(state, &format!("Relatório ({label}): modo {mode} | {report} | {} {enc} | {} de vídeo em {secs:.0} s", CODECS[codec], clock(duration)));
    }
    result
}

/// Aviso inofensivo da libdvdread que disco de gravador de mesa repete a cada meio segundo: esconderia o erro de verdade no log.
const DISC_NOISE: &str = "libdvdread: CHECK_VALUE";

/// Roda os processos ligados um no outro e acompanha o progresso do último (o ffmpeg que grava).
fn run_chain(cmds: Vec<Command>, duration: f64, title: &str, job: &Job, state: &Mutex<State>, cancel: &AtomicBool) -> Result<(), String> {
    cmds.iter().for_each(|c| log(state, &format!("$ {c:?}")));
    let mut chain = Chain::spawn(cmds)?;
    let errs: Vec<_> = chain.0.iter_mut().map(|c| c.stderr.take().unwrap()).collect();
    let stdout = chain.0.last_mut().unwrap().stdout.take().unwrap();
    let mut said: Vec<String> = Vec::new();
    std::thread::scope(|sc| {
        // avisos/erros vão pro log na hora
        let readers: Vec<_> = errs.into_iter().map(|e| sc.spawn(|| BufReader::new(e).lines().map_while(Result::ok).filter(|l| !l.starts_with(DISC_NOISE)).inspect(|l| log(state, l)).collect::<Vec<_>>())).collect();
        let (mut frame, mut fps, mut speed, mut p, mut bytes) = (String::new(), String::new(), String::new(), 0.0, 0.0);
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if cancel.load(Ordering::SeqCst) {
                chain.kill();
                break;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            match k {
                "frame" => frame = v.into(),
                "fps" => fps = v.into(),
                "speed" => speed = v.trim().into(),
                "total_size" => bytes = v.parse().unwrap_or(bytes),
                "out_time_us" => {
                    p = v.parse::<f64>().map_or(p, |us| (us / 1e6 / duration).clamp(0.0, 1.0));
                    // progresso de tudo (várias partes somadas); ritmo real até agora, só a partir de 1% pra não chutar
                    let all = (job.done + p * duration) / job.total;
                    let left = if all > 0.01 {
                        let t = job.started.elapsed().as_secs_f64();
                        format!("\n{}, arquivo final {}", eta(t * (1.0 - all) / all), size((job.bytes + bytes) / all))
                    } else {
                        String::new()
                    };
                    set(state, format!("{title} {:.0}%{left}", all * 100.0), all);
                }
                "progress" => log(state, &format!("{:5.1}%  frame={frame}  fps={fps}  velocidade={speed}", p * 100.0)),
                _ => {}
            }
        }
        for r in readers {
            said.extend(r.join().unwrap_or_default());
        }
    });
    let (mut ok, mut crashed) = (true, false);
    let last = chain.0.len() - 1;
    for (i, c) in chain.0.iter_mut().enumerate() {
        let status = c.wait().map_err(|e| e.to_string())?;
        ok &= status.success();
        crashed |= i > 0 && i < last && motor::crashed(status); // no meio fica o motor
    }
    if cancel.load(Ordering::SeqCst) {
        return Err("Cancelado.".into());
    }
    if !ok {
        return Err(format!("{}:\n{}", if crashed { motor::CRASH } else { "Falhou" }, said[said.len().saturating_sub(3)..].join("\n")));
    }
    Ok(())
}

/// ~/.config/dvd2mp4.conf, %APPDATA%\dvd2mp4.conf ou ~/Library/Preferences/dvd2mp4.conf
fn config_path() -> Option<PathBuf> {
    let var = |k| std::env::var_os(k).map(PathBuf::from);
    let dir = if cfg!(windows) {
        var("APPDATA")?
    } else if cfg!(target_os = "macos") {
        var("HOME")?.join("Library/Preferences")
    } else {
        var("XDG_CONFIG_HOME").or_else(|| Some(var("HOME")?.join(".config")))?
    };
    Some(dir.join("dvd2mp4.conf"))
}

/// Uma linha por escolha, sempre na mesma ordem; opção nova entra no fim e a versão do app fica na linha 19.
fn settings_text() -> String {
    let i = |a: &AtomicUsize| a.load(Ordering::SeqCst);
    let dest = OUT_DIR.lock().unwrap().as_ref().map(|d| d.display().to_string()).unwrap_or_default();
    let wm = WM.lock().unwrap().clone();
    let logo = wm.path.as_ref().map(|d| d.display().to_string()).unwrap_or_default();
    format!(
        "{}\n{}\n{}\n{}\n{dest}\n{logo}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
        i(&CODEC), i(&RES) + 1, i(&FMT), ENC_CHOICE.lock().unwrap(), wm.size, wm.opacity, wm.x, wm.y, u8::from(wm.on), u8::from(DEBLOCK.load(Ordering::SeqCst)),
        i(&motor::MODE), i(&motor::PRESET), i(&motor::BACKEND), u8::from(motor::FIX.load(Ordering::SeqCst)), u8::from(motor::NNEDI.load(Ordering::SeqCst)), i(&motor::FRAME), env!("CARGO_PKG_VERSION")
    )
}

/// Aplica um arquivo de configuração; linha inválida (arquivo antigo/editado) mantém o padrão.
fn apply_settings(text: &str) {
    let mut l = text.lines();
    // resolução: no arquivo, 0 era o 720p, que saiu na v0.5.1 (quem usava vai pro 1080p)
    for (atomic, len, removed) in [(&CODEC, CODECS.len(), 0), (&RES, RESOLUTIONS.len(), 1), (&FMT, FORMATS.len(), 0)] {
        if let Some(v) = l.next().and_then(|v| v.parse::<usize>().ok()).map(|v| v.saturating_sub(removed)).filter(|v| *v < len) {
            atomic.store(v, Ordering::SeqCst);
        }
    }
    if let Some(e) = l.next().and_then(|e| encoder_names().into_iter().find(|n| *n == e)) {
        *ENC_CHOICE.lock().unwrap() = e;
    }
    // pasta apagada/pendrive fora → volta pra ao lado do original
    *OUT_DIR.lock().unwrap() = l.next().map(PathBuf::from).filter(|d| d.is_dir());
    let mut guard = WM.lock().unwrap();
    let wm = &mut *guard; // campos emprestados separados no for abaixo
    wm.path = l.next().map(PathBuf::from).filter(|p| p.is_file());
    for (v, lo, hi) in [(&mut wm.size, 0.03, 0.5), (&mut wm.opacity, 0.1, 1.0), (&mut wm.x, 0.0, 1.0), (&mut wm.y, 0.0, 1.0)] {
        if let Some(n) = l.next().and_then(|n| n.parse::<f64>().ok()).filter(|n| (lo..=hi).contains(n)) {
            *v = n;
        }
    }
    // configuração sem essa linha (v0.3.0 antiga): ligada se tinha imagem
    let on = l.next().is_none_or(|v| v == "1"); // lida mesmo sem imagem, senão as linhas seguintes escorregam
    wm.on = wm.path.is_some() && on;
    DEBLOCK.store(l.next() == Some("1"), Ordering::SeqCst);
    // v0.5: configuração antiga sem estas linhas fica no BWDIF de sempre
    let mut index = |a: &AtomicUsize, len: usize| {
        if let Some(v) = l.next().and_then(|v| v.parse().ok()).filter(|v| *v < len) {
            a.store(v, Ordering::SeqCst);
        }
    };
    index(&motor::MODE, motor::MODES.len());
    index(&motor::PRESET, motor::PRESETS.len());
    index(&motor::BACKEND, motor::BACKENDS.len());
    motor::FIX.store(l.next() != Some("0"), Ordering::SeqCst);
    motor::NNEDI.store(l.next() == Some("1"), Ordering::SeqCst);
    if let Some(v) = l.next().and_then(|v| v.parse().ok()).filter(|v| *v < motor::FRAMES.len()) {
        motor::FRAME.store(v, Ordering::SeqCst);
    }
}

fn save_settings() {
    if let Some(p) = config_path() {
        p.parent().map(std::fs::create_dir_all);
        std::fs::write(p, settings_text()).ok();
    }
}

fn wm_label(b: &mut Button) {
    let wm = WM.lock().unwrap().clone();
    match wm.path.as_ref().filter(|_| wm.on).and_then(|p| p.file_name()) {
        Some(n) => b.set_label(&format!("💧 Marca d'água: {}", n.to_string_lossy())),
        None => b.set_label("💧 Marca d'água: nenhuma (opcional)"),
    }
    b.redraw();
}

const PREVIEW_H: u32 = 360;

/// O ffmpeg incluso não lê SVG: rasteriza com o nanosvg do FLTK (1080 px de altura, fundo transparente) e grava um PNG.
fn svg_to_png(svg: &Path, png: &Path) -> Option<()> {
    let probe = SvgImage::load(svg).ok()?;
    let h = 1080;
    let w = (probe.w() as f64 * h as f64 / probe.h().max(1) as f64).round().max(1.0) as i32;
    let mut img = probe.copy_sized(w, h);
    img.normalize();
    let rgb = img.to_rgb().ok()?;
    if rgb.depth() != ColorDepth::Rgba8 {
        return None;
    }
    let mut child = tool("ffmpeg")
        .args(["-v", "error", "-nostdin", "-y", "-f", "rawvideo", "-pix_fmt", "rgba", "-s", &format!("{w}x{h}"), "-i", "-", "-frames:v", "1"])
        .arg(png)
        .stdin(Stdio::piped())
        .spawn()
        .ok()?;
    std::io::Write::write_all(&mut child.stdin.take()?, &rgb.to_rgb_data()).ok()?;
    child.wait().ok()?.success().then_some(())
}

/// Quadro do DVD (ou um fundo cinza, sem DVD) na altura do preview, em PNG.
fn preview_base(src: &Option<(PathBuf, u32, f64)>) -> Option<Vec<u8>> {
    let vf = format!("bwdif=deint=interlaced,scale='trunc({PREVIEW_H}*{}/2)*2':{PREVIEW_H},setsar=1", dar());
    let grab = |args: Vec<String>| {
        let out = tool("ffmpeg").args(["-v", "error", "-nostdin"]).args(&args).args(["-frames:v", "1", "-vf", &vf, "-f", "image2pipe", "-c:v", "png", "-"]).output().ok()?;
        Some(out.stdout).filter(|b| !b.is_empty())
    };
    let gray = || grab(vec!["-f".into(), "lavfi".into(), "-i".into(), format!("color=c=0x404040:s=640x{PREVIEW_H}")]);
    let Some((p, t, d)) = src else { return gray() };
    // um pouco pra dentro do título (abertura costuma ser preta); se o trecho estiver ilegível, tenta o começo
    [(d * 0.2).min(120.0), 0.0].iter().find_map(|ss| {
        grab([src_args(p, *t), vec!["-ss".into(), format!("{ss:.1}"), "-i".into(), p.display().to_string()]].concat())
    }).or_else(gray)
}

/// Quadro de fundo com o logo aplicado pelo mesmo filtro da conversão: o preview é o resultado.
fn preview_render(base: &Path, wm: &Watermark) -> Option<Vec<u8>> {
    let logo = wm.path.as_ref().filter(|p| wm.on && p.is_file())?;
    let out = tool("ffmpeg")
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(base)
        .arg("-i")
        .arg(logo)
        .args(["-filter_complex", &wm_graph("null", "", PREVIEW_H, wm), "-map", "[vout]", "-frames:v", "1", "-f", "image2pipe", "-c:v", "png", "-"])
        .output()
        .ok()?;
    Some(out.stdout).filter(|b| !b.is_empty())
}

/// Guarda uma cópia da imagem na pasta de configuração (SVG vira PNG), apagando a anterior:
/// a última imagem continua lá mesmo se o original for apagado ou movido.
fn keep_logo(dir: &Path, file: &Path) -> Result<PathBuf, String> {
    let name = file.file_name().ok_or("Arquivo inválido.")?;
    let svg = file.extension().is_some_and(|e| e.eq_ignore_ascii_case("svg"));
    let kept = if svg { dir.join(name).with_extension("png") } else { dir.join(name) };
    let tmp = dir.with_extension("novo"); // monta ao lado e troca: se falhar, a anterior continua
    std::fs::remove_dir_all(&tmp).ok();
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let staged = tmp.join(kept.file_name().unwrap());
    let ok = if svg { svg_to_png(file, &staged).is_some() } else { std::fs::copy(file, &staged).is_ok() };
    if !ok {
        std::fs::remove_dir_all(&tmp).ok();
        return Err(if svg { "Não consegui ler esse SVG. Tente exportar como PNG.".into() } else { "Não consegui copiar essa imagem.".into() });
    }
    std::fs::remove_dir_all(dir).ok();
    std::fs::rename(&tmp, dir).map_err(|e| e.to_string())?;
    Ok(kept)
}

fn watermark_window(src: Option<(PathBuf, u32, f64)>, mainbtn: Button) {
    let mut win = Window::default().with_size(680, 640).with_label("Marca d'água");
    let mut view = Frame::new(20, 20, 640, PREVIEW_H as i32, "Carregando o quadro do DVD…");
    view.set_frame(FrameType::FlatBox);
    view.set_color(theme::field());
    let mut pickb = Button::new(20, 395, 180, 30, "🖼 Escolher imagem…");
    let mut use_check = CheckButton::new(210, 395, 190, 30, " Usar marca d'água");
    theme::check_style(&mut use_check);
    use_check.set_checked(WM.lock().unwrap().on);
    let mut hint = Frame::new(400, 395, 260, 30, "Clique ou arraste no vídeo");
    hint.set_label_size(13);
    hint.set_label_color(theme::weak());
    let wm0 = WM.lock().unwrap().clone();
    let mut size = HorNiceSlider::new(130, 445, 530, 24, "Tamanho");
    size.set_bounds(0.03, 0.5);
    size.set_value(wm0.size);
    let mut opacity = HorNiceSlider::new(130, 485, 530, 24, "Opacidade");
    opacity.set_bounds(0.1, 1.0);
    opacity.set_value(wm0.opacity);
    let mut xs = HorNiceSlider::new(130, 525, 530, 24, "Horizontal");
    xs.set_bounds(0.0, 1.0);
    xs.set_value(wm0.x);
    let mut ys = HorNiceSlider::new(130, 565, 530, 24, "Vertical");
    ys.set_bounds(0.0, 1.0);
    ys.set_value(wm0.y);
    for sl in [&mut size, &mut opacity, &mut xs, &mut ys] {
        sl.set_align(Align::Left);
        sl.set_label_size(15);
        sl.set_color(theme::button());
        sl.set_selection_color(theme::accent());
        sl.set_frame(FrameType::RFlatBox);
        sl.set_trigger(CallbackTrigger::Release);
    }
    let mut done = Button::new(560, 600, 100, 30, "Pronto");
    theme::button_style(&mut pickb);
    theme::primary(&mut done);
    win.end();
    win.make_modal(true);
    win.show();
    app::flush();

    // shortcut: base no temp do sistema (~200 KB); arquivos de vídeo nunca passam por aqui
    let base = std::env::temp_dir().join("dvd2mp4-preview.png");
    if let Some(png) = preview_base(&src) {
        std::fs::write(&base, png).ok();
    }
    // desenha o preview; guarda o tamanho da imagem pra converter clique em posição
    let shown: Rc<RefCell<(i32, i32)>> = Default::default();
    let redraw = {
        let (mut view, base, shown, mut mainbtn) = (view.clone(), base.clone(), shown.clone(), mainbtn.clone());
        move || {
            let wm = WM.lock().unwrap().clone();
            let png = preview_render(&base, &wm).or_else(|| std::fs::read(&base).ok());
            match png.and_then(|b| PngImage::from_data(&b).ok()) {
                Some(img) => {
                    *shown.borrow_mut() = (img.w(), img.h());
                    view.set_label("");
                    view.set_image(Some(img));
                }
                None => view.set_label("Não consegui gerar o preview."),
            }
            view.redraw();
            wm_label(&mut mainbtn);
            save_settings();
        }
    };
    redraw.clone()();

    let mut rd = redraw.clone();
    let use_it = use_check.clone();
    pickb.set_callback(move |_| {
        let mut c = dialog::NativeFileChooser::new(dialog::NativeFileChooserType::BrowseFile);
        c.set_filter("Imagem\t*.{png,PNG,svg,SVG,jpg,JPG,jpeg,JPEG,webp,WEBP,bmp,BMP}");
        c.show();
        let file = c.filename();
        if file.as_os_str().is_empty() {
            return;
        }
        let dir = config_path().map(|c| c.with_file_name("dvd2mp4-logo"));
        match dir.ok_or_else(|| "Sem pasta de configuração.".to_string()).and_then(|d| keep_logo(&d, &file)) {
            Ok(kept) => {
                let mut w = WM.lock().unwrap();
                w.path = Some(kept);
                w.on = true;
            }
            Err(e) => {
                dialog::alert_default(&e);
                return;
            }
        }
        use_it.set_checked(true);
        rd();
    });
    let mut rd = redraw.clone();
    use_check.set_callback(move |c| {
        let mut w = WM.lock().unwrap();
        if w.path.is_none() {
            c.set_checked(false); // sem imagem ainda: escolher uma liga sozinho
            return;
        }
        w.on = c.is_checked();
        drop(w);
        rd();
    });
    let mut rd = redraw.clone();
    size.set_callback(move |s| {
        WM.lock().unwrap().size = s.value();
        rd();
    });
    let mut rd = redraw.clone();
    opacity.set_callback(move |s| {
        WM.lock().unwrap().opacity = s.value();
        rd();
    });
    let mut rd = redraw.clone();
    xs.set_callback(move |s| {
        WM.lock().unwrap().x = s.value();
        rd();
    });
    let mut rd = redraw.clone();
    ys.set_callback(move |s| {
        WM.lock().unwrap().y = s.value();
        rd();
    });
    // clique/arraste: o centro do logo vai pra onde o mouse está
    let mut rd = redraw.clone();
    let mut last = std::time::Instant::now();
    let (mut xs, mut ys) = (xs.clone(), ys.clone());
    view.handle(move |f, ev| {
        if !matches!(ev, Event::Push | Event::Drag | Event::Released) {
            return false;
        }
        let (iw, ih) = *shown.borrow();
        let wm = WM.lock().unwrap().clone();
        let Some(logo) = wm.path.as_ref().filter(|_| wm.on).and_then(|p| SharedImage::load(p).ok()) else { return true };
        if iw == 0 || ih == 0 || logo.h() == 0 {
            return true;
        }
        let (ox, oy) = (f.x() + (f.w() - iw) / 2, f.y() + (f.h() - ih) / 2);
        let lh = ih as f64 * wm.size;
        let lw = lh * logo.w() as f64 / logo.h() as f64;
        let place = |m: i32, o: i32, full: i32, l: f64| ((m - o) as f64 - l / 2.0) / (full as f64 - l).max(1.0);
        {
            let mut w = WM.lock().unwrap();
            w.x = place(app::event_x(), ox, iw, lw).clamp(0.0, 1.0);
            w.y = place(app::event_y(), oy, ih, lh).clamp(0.0, 1.0);
            xs.set_value(w.x); // os controles acompanham o arrasto
            ys.set_value(w.y);
        }
        // arrastando: no máximo ~6 previews por segundo (cada um é um ffmpeg)
        if ev != Event::Drag || last.elapsed().as_millis() > 150 {
            rd();
            last = std::time::Instant::now();
        }
        true
    });
    let mut w = win.clone();
    done.set_callback(move |_| w.hide());
}

const WIDTH: i32 = 800;
/// Altura da faixa das abas, em cima de tudo.
const TABS: i32 = 44;
const CHANGES: &str = include_str!("../MUDANCAS.txt");

/// Novidades das versões depois de `last` até a atual (sem saber a anterior: só as da atual).
fn changes_since(last: Option<&str>) -> String {
    let current = env!("CARGO_PKG_VERSION");
    CHANGES.split("\n\n").filter(|b| {
        let v = b.lines().next().unwrap_or("").trim_start_matches('v').trim();
        !newer(v, current) && last.map_or(v == current, |l| newer(v, l))
    }).collect::<Vec<_>>().join("\n\n").trim().to_string()
}

/// Versão que gravou a configuração: Some(None) = de antes de ela ser anotada; None = primeira vez que o app abre.
fn settings_version(text: Option<&str>) -> Option<Option<&str>> {
    text.map(|t| t.lines().nth(18).filter(|v| v.contains('.')))
}

/// Pop-up único depois de uma atualização, com as novidades.
fn changes_window(text: &str) {
    let mut win = Window::default().with_size(560, 400).with_label("Novidades");
    let mut head = Frame::new(20, 14, 520, 30, None);
    head.set_label(&format!("Atualizado para a versão {}", env!("CARGO_PKG_VERSION")));
    head.set_label_size(18);
    head.set_label_color(theme::accent());
    let mut view = TextDisplay::new(20, 54, 520, 290, "");
    let mut buf = TextBuffer::default();
    buf.set_text(text);
    view.set_buffer(buf);
    view.wrap_mode(fltk::text::WrapMode::AtBounds, 0);
    view.set_frame(FrameType::RFlatBox);
    view.set_color(theme::field());
    view.set_text_color(theme::text());
    view.set_text_size(14);
    let mut ok = Button::new(440, 356, 100, 30, "Entendi");
    theme::primary(&mut ok);
    win.end();
    win.make_modal(true);
    win.show();
    ok.set_callback(move |_| win.hide());
}

/// A caixa "Proporção", igual nas duas abas.
fn aspect_choice(x: i32, y: i32, w: i32) -> Choice {
    let mut c = Choice::new(x, y, w, 30, "Proporção:");
    c.add_choice(&ASPECTS.join("|"));
    c.set_value(0);
    c.set_tooltip("Automática usa a anotada no DVD. Se a imagem larga aparece espremida em 4:3, escolha 16:9. Volta para Automática quando você abre outro DVD.");
    theme::choice_style(&mut c);
    c
}

/// Coluna da direita: motor de desentrelaçamento, correção, upscale e cortes. Devolve (o que trava durante a conversão, botão do preview, texto dos trechos).
fn side_panel() -> (fltk::group::Group, Button, Frame, Choice) {
    let mut g = fltk::group::Group::new(520, 12, 260, 384, None);
    g.set_frame(FrameType::RFlatBox);
    g.set_color(theme::group());
    let mut head = Frame::new(532, 18, 236, 24, "Desentrelaçar com");
    head.set_align(Align::Inside | Align::Left);
    head.set_label_size(15);
    let mut bwdif = Button::new(532, 46, 114, 32, "BWDIF");
    let mut qtgmc = Button::new(654, 46, 114, 32, "QTGMC");
    bwdif.set_tooltip("Rápido e leve");
    qtgmc.set_tooltip("Mais lento e bem mais limpo: aproveita os quadros vizinhos");
    theme::button_style(&mut bwdif);
    theme::button_style(&mut qtgmc);
    let mut preset = Choice::new(628, 88, 140, 30, "Preset:");
    preset.add_choice(&motor::PRESETS.join("|"));
    preset.set_value(motor::PRESET.load(Ordering::SeqCst) as i32);
    preset.set_tooltip("De Draft (mais rápido) a Placebo (mais lento)");
    let mut backend = Choice::new(628, 126, 140, 30, "Processar na:");
    backend.add_choice(&motor::BACKENDS.map(|b| b.0).join("|"));
    backend.set_value(motor::BACKEND.load(Ordering::SeqCst) as i32);
    backend.set_tooltip("Automático mede as duas e usa a mais rápida. A placa só entra se der o mesmo resultado da CPU.");
    let mut fix = CheckButton::new(532, 166, 236, 28, " Corrigir erros do DVD");
    fix.set_checked(motor::FIX.load(Ordering::SeqCst));
    fix.set_tooltip("Só refaz o que está estragado: blocos, quadros repetidos, campos trocados. Funciona com QTGMC ou NNEDI.");
    let mut nnedi = CheckButton::new(532, 198, 236, 28, " Upscale NNEDI");
    nnedi.set_checked(motor::NNEDI.load(Ordering::SeqCst));
    nnedi.set_tooltip("Amplia até a resolução escolhida com contornos mais lisos que o upscale comum");
    let mut quadro = Choice::new(600, 232, 168, 30, "Quadro:");
    quadro.add_choice(&motor::FRAMES.join("|"));
    quadro.set_value(motor::FRAME.load(Ordering::SeqCst) as i32);
    let mut cuts = Button::new(532, 280, 236, 36, "✂ Preview e cortes");
    theme::button_style(&mut cuts);
    let mut info = Frame::new(532, 320, 236, 30, "");
    info.set_label_size(13);
    info.set_label_color(theme::weak());
    info.set_align(Align::Inside | Align::Wrap | Align::Center);
    let mut aspect = aspect_choice(628, 356, 140);
    aspect.set_callback(|c| ASPECT.store(c.value().max(0) as usize, Ordering::SeqCst));
    g.end();
    theme::check_style(&mut fix);
    theme::check_style(&mut nnedi);
    for c in [&mut preset, &mut backend, &mut quadro] {
        theme::choice_style(c);
    }
    // mostra só o que vale pro modo escolhido
    let refresh = {
        let (mut bwdif, mut qtgmc, mut preset, mut backend, mut quadro, mut fix, nnedi, mut g) =
            (bwdif.clone(), qtgmc.clone(), preset.clone(), backend.clone(), quadro.clone(), fix.clone(), nnedi.clone(), g.clone());
        move || {
            let (q, n) = (motor::MODE.load(Ordering::SeqCst) == 1, motor::NNEDI.load(Ordering::SeqCst));
            theme::toggle(&mut bwdif, !q);
            theme::toggle(&mut qtgmc, q);
            nnedi.set_checked(n);
            if q { preset.show() } else { preset.hide() }
            if q || n { backend.show() } else { backend.hide() }
            if q || n { fix.activate() } else { fix.deactivate() }
            if n { quadro.show() } else { quadro.hide() }
            g.redraw();
        }
    };
    refresh.clone()();
    // liga algo que precisa do motor: confere antes que ele abre neste computador
    let try_engine = || match motor::ready() {
        Ok(_) => true,
        Err(e) => { dialog::alert_default(&e); false }
    };
    let mut rf = refresh.clone();
    bwdif.set_callback(move |_| {
        motor::MODE.store(0, Ordering::SeqCst);
        save_settings();
        rf();
    });
    let mut rf = refresh.clone();
    qtgmc.set_callback(move |_| {
        if try_engine() {
            motor::MODE.store(1, Ordering::SeqCst);
            save_settings();
            rf();
        }
    });
    let mut rf = refresh.clone();
    nnedi.set_callback(move |c| {
        motor::NNEDI.store(c.is_checked() && try_engine(), Ordering::SeqCst);
        save_settings();
        rf();
    });
    fix.set_callback(|c| {
        motor::FIX.store(c.is_checked(), Ordering::SeqCst);
        save_settings();
    });
    for (c, a) in [(&mut preset, &motor::PRESET), (&mut backend, &motor::BACKEND), (&mut quadro, &motor::FRAME)] {
        c.set_callback(move |c| {
            a.store(c.value().max(0) as usize, Ordering::SeqCst);
            save_settings();
        });
    }
    (g, cuts, info, aspect)
}

fn save_label(b: &mut Button) {
    b.set_label(&match OUT_DIR.lock().unwrap().as_deref() {
        Some(d) => format!("💾 Salvar em: {}", d.file_name().map_or(d.display().to_string(), |n| n.to_string_lossy().into())),
        None => "💾 Salvar em: junto do DVD".into(),
    });
}

/// A pasta vale pras duas abas; o laço da janela atualiza os botões.
fn choose_out_dir() {
    let mut c = dialog::NativeFileChooser::new(dialog::NativeFileChooserType::BrowseDir);
    c.show();
    if !c.filename().as_os_str().is_empty() {
        *OUT_DIR.lock().unwrap() = Some(c.filename());
        save_settings();
        app::awake();
    }
}

fn open_folder(dir: &Path) {
    let opener = if cfg!(windows) { "explorer" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    Command::new(opener).arg(dir).spawn().ok();
}

fn main() {
    let saved = config_path().and_then(|p| std::fs::read_to_string(p).ok());
    if let Some(text) = &saved {
        apply_settings(text);
    }
    if let Some((target, _)) = install_target() {
        std::fs::remove_file(target.with_extension("old.exe")).ok(); // sobra da última atualização no Windows
    }
    let app = app::App::default().with_scheme(app::Scheme::Gtk);
    theme::apply();
    let (fill, hover) = (theme::field(), theme::selected());
    let shared: Shared = Default::default();
    let selected: Rc<RefCell<Option<PathBuf>>> = Default::default();

    let mut win = Window::default().with_size(WIDTH, TABS + 500).with_label("DVD para MP4");
    let mut tab_mp4 = Button::new(20, 8, 180, 32, "Converter (MP4)");
    let mut tab_mkv = Button::new(208, 8, 180, 32, "Remuxar em MKV");
    theme::button_style(&mut tab_mp4);
    theme::button_style(&mut tab_mkv);
    // cada aba é desenhada a partir do topo e depois desce o grupo inteiro, com o que tem dentro
    let mut mp4 = fltk::group::Group::new(0, 0, WIDTH, 760, None);
    let mut title = Frame::new(0, 12, 520, 34, "DVD → MP4 (59,94 fps)");
    title.set_label_size(20);
    title.set_label_color(Color::White);
    let mut drop = Frame::new(20, 55, 480, 90, "Arraste aqui uma ISO, pasta ou MKV do DVD");
    drop.set_frame(FrameType::RFlatBox);
    drop.set_color(fill);
    drop.set_label_size(17);
    drop.set_align(Align::Inside | Align::Wrap | Align::Center);
    let mut iso = Button::new(20, 160, 150, 36, "📀 ISO ou MKV…");
    let mut dir = Button::new(180, 160, 150, 36, "📁 Abrir pasta…");
    let mut drive = Button::new(340, 160, 160, 36, "💿 Ler do DVD");
    let mut codec = Choice::new(72, 206, 95, 30, "Codec:");
    codec.add_choice(&CODECS.join("|"));
    codec.set_value(CODEC.load(Ordering::SeqCst) as i32);
    codec.set_callback(|c| {
        CODEC.store(c.value().max(0) as usize, Ordering::SeqCst);
        save_settings();
    });
    let mut res = Choice::new(252, 206, 85, 30, "Resolução:");
    res.add_choice(&RESOLUTIONS.map(|(h, _)| format!("{h}p")).join("|"));
    res.set_value(RES.load(Ordering::SeqCst) as i32);
    let mut fmt = Choice::new(412, 206, 88, 30, "Formato:");
    fmt.add_choice(&FORMATS.join("|"));
    fmt.set_value(FMT.load(Ordering::SeqCst) as i32);
    fmt.set_callback(|c| {
        FMT.store(c.value().max(0) as usize, Ordering::SeqCst);
        save_settings();
    });
    let mut encsel = Choice::new(72, 246, 150, 30, "Encoder:");
    encsel.add_choice(&encoder_names().join("|"));
    let current = *ENC_CHOICE.lock().unwrap();
    encsel.set_value(encoder_names().iter().position(|n| *n == current).unwrap_or(0) as i32);
    encsel.set_callback(|c| {
        *ENC_CHOICE.lock().unwrap() = encoder_names()[c.value().max(0) as usize];
        save_settings();
    });
    let mut savebtn = Button::new(240, 246, 260, 30, "");
    save_label(&mut savebtn);
    savebtn.set_callback(|_| choose_out_dir());
    let mut titlesel = Choice::new(72, 286, 428, 30, "Título:");
    titlesel.deactivate();
    titlesel.set_callback(|_| app::awake()); // o texto dos trechos muda com o título
    for c in [&mut codec, &mut res, &mut fmt, &mut encsel, &mut titlesel] {
        theme::choice_style(c);
    }
    res.set_callback(|c| {
        RES.store(c.value().max(0) as usize, Ordering::SeqCst);
        save_settings();
    });
    let mut wmbtn = Button::new(20, 326, 340, 30, "");
    let mut deblock = CheckButton::new(372, 326, 128, 30, " Deblocking");
    theme::check_style(&mut deblock);
    deblock.set_checked(DEBLOCK.load(Ordering::SeqCst));
    deblock.set_tooltip("Suaviza os quadradinhos de DVD com pouco bitrate (fica mais lento: usa a CPU)");
    deblock.set_callback(|c| {
        DEBLOCK.store(c.is_checked(), Ordering::SeqCst);
        save_settings();
    });
    let mut bar = Progress::new(20, 370, 480, 22, "");
    bar.set_maximum(1.0);
    bar.set_frame(FrameType::RFlatBox);
    bar.set_color(theme::button());
    bar.set_selection_color(theme::accent().darker());
    bar.set_label_color(Color::White);
    let mut status = Frame::new(20, 396, 480, 54, "");
    status.set_align(Align::Inside | Align::Wrap | Align::Center);
    let mut go = Button::new(20, 456, 120, 30, "▶ Iniciar");
    theme::primary(&mut go);
    go.deactivate();
    let mut cancel = Button::new(20, 456, 120, 30, "Cancelar");
    let mut open = Button::new(150, 456, 200, 30, "Abrir pasta do vídeo");
    let mut logbtn = Button::new(380, 456, 120, 30, "Ver log ▾");
    for b in [&mut iso, &mut dir, &mut drive, &mut savebtn, &mut wmbtn, &mut cancel, &mut open, &mut logbtn] {
        theme::button_style(b);
    }
    let (mut side, mut cutbtn, mut cutinfo, aspect) = side_panel();
    let mut logbuf = TextBuffer::default();
    let mut logview = TextDisplay::new(20, 500, WIDTH - 40, 250, "");
    logview.set_buffer(logbuf.clone());
    logview.set_frame(FrameType::RFlatBox);
    logview.set_color(fill);
    logview.set_text_color(theme::text());
    logview.set_text_font(Font::Courier);
    logview.set_text_size(12);
    logview.hide();
    mp4.end();
    mp4.set_pos(0, TABS);
    let mut mkv = remux::Tab::new(500);
    mkv.group.set_pos(0, TABS);
    win.end();
    win.make_resizable(false);
    win.set_icon(SvgImage::from_data(include_str!("../ci/dvd2mp4.svg")).ok());
    win.set_callback(|_| if app::event() == Event::Close { app::quit() }); // fecha o preview junto
    win.show();
    if let Some(last) = settings_version(saved.as_deref()) && last != Some(env!("CARGO_PKG_VERSION")) {
        let text = changes_since(last);
        if !text.is_empty() {
            changes_window(&text);
        }
    }
    save_settings(); // anota a versão: o pop-up não aparece de novo

    if !Path::new(DRIVE).exists() {
        drive.hide();
    }
    let pick = {
        let (sel, mut d, st, mut aspect) = (selected.clone(), drop.clone(), shared.0.clone(), aspect.clone());
        move |p: PathBuf| {
            let mut s = st.lock().unwrap();
            if s.running {
                return; // arrastar outro DVD no meio da conversão não troca nada
            }
            d.set_label(&format!("✔ {}\n\nescolha as opções e clique em Iniciar", p.display()));
            // a proporção forçada era do disco anterior (escolhida antes de abrir o primeiro, vale pra ele)
            if sel.replace(Some(p.clone())).is_some_and(|old| old != p) {
                aspect.set_value(0);
                ASPECT.store(0, Ordering::SeqCst);
            }
            s.titles = None;
            s.msg = "Lendo os títulos do DVD…".into();
            let st = st.clone();
            std::thread::spawn(move || {
                let t = list_titles(&p);
                let mut s = st.lock().unwrap();
                s.msg = match t.len() {
                    0 => "Não consegui ler isso como DVD.\nUse uma ISO de DVD, uma pasta VIDEO_TS, um MKV do DVD ou um disco no leitor.".into(),
                    1 => String::new(),
                    n => format!("{n} títulos no DVD — o mais longo já está escolhido."),
                };
                s.titles = Some((p, t));
                app::awake();
            });
        }
    };
    let mut pk = pick.clone();
    iso.set_callback(move |_| {
        let mut c = dialog::NativeFileChooser::new(dialog::NativeFileChooserType::BrowseFile);
        c.set_filter("ISO ou vídeo do DVD\t*.{iso,ISO,mkv,MKV,vob,VOB,mpg,MPG,mpeg,MPEG}");
        c.show();
        if !c.filename().as_os_str().is_empty() {
            pk(c.filename());
        }
    });
    let mut pk = pick.clone();
    dir.set_callback(move |_| {
        let mut c = dialog::NativeFileChooser::new(dialog::NativeFileChooserType::BrowseDir);
        c.show();
        if !c.filename().as_os_str().is_empty() {
            pk(c.filename());
        }
    });
    let mut pk = pick.clone();
    drive.set_callback(move |_| pk(DRIVE.into()));
    let (sh, ts) = (shared.clone(), titlesel.clone());
    go.set_callback(move |_| {
        let picked = sh.0.lock().unwrap().titles.as_ref().and_then(|(p, t)| Some((p.clone(), pick_from(t, ts.value())?)));
        if let Some((p, pick)) = picked {
            start(p, pick, &sh);
        }
    });
    wm_label(&mut wmbtn);
    wmbtn.deactivate(); // até escolher um DVD
    let (st, ts) = (shared.0.clone(), titlesel.clone());
    wmbtn.set_callback(move |b| {
        // quadro de fundo: o título escolhido (ou o mais longo, nos modos "todos")
        let src = st.lock().unwrap().titles.as_ref().and_then(|(p, t)| {
            let i = usize::try_from(ts.value()).ok().filter(|i| *i < t.len()).unwrap_or(longest(t));
            t.get(i).map(|&(n, d)| (p.clone(), n, d))
        });
        watermark_window(src, b.clone());
    });
    let chosen = {
        let (st, ts) = (shared.0.clone(), titlesel.clone());
        move || st.lock().unwrap().titles.as_ref().and_then(|(p, t)| {
            let i = usize::try_from(ts.value()).ok().filter(|i| *i < t.len()).unwrap_or(longest(t));
            t.get(i).map(|&(n, d)| (p.clone(), n, d))
        })
    };
    {
        let (st, chosen, ts) = (shared.0.clone(), chosen.clone(), titlesel.clone());
        cutbtn.set_callback(move |_| {
            let Some(src) = chosen() else { return };
            // cortes são de um título só: em "todos", passa pro título que vai aparecer
            if let Some(i) = st.lock().unwrap().titles.as_ref().and_then(|(_, t)| t.iter().position(|x| x.0 == src.1)) {
                ts.clone().set_value(i as i32);
            }
            // duração exata: a do IFO pode mentir
            let real = if src.0.starts_with("/dev") { None } else { title_duration(&src.0, src.1, true) };
            let chosen = chosen.clone();
            preview::window((src.0, src.1, real.unwrap_or(src.2)), st.clone(), move || chosen().map(|s| (s.0, s.1)), app::awake);
        });
    }
    let flag = shared.1.clone();
    cancel.set_callback(move |_| flag.store(true, Ordering::SeqCst));
    let st = shared.0.clone();
    open.set_callback(move |_| {
        if let Some(d) = st.lock().unwrap().output.as_deref().and_then(Path::parent) {
            open_folder(d);
        }
    });

    let (mut w, mut lv) = (win.clone(), logview.clone());
    logbtn.set_callback(move |b| {
        if lv.visible() {
            lv.hide();
            w.set_size(WIDTH, TABS + 500);
            b.set_label("Ver log ▾");
        } else {
            w.set_size(WIDTH, TABS + 765);
            lv.show();
            b.set_label("Ocultar log ▴");
        }
    });

    let show_tab = {
        let (mut a, mut b, mut g, mut k, mut w, lv) = (tab_mp4.clone(), tab_mkv.clone(), mp4.clone(), mkv.group.clone(), win.clone(), logview.clone());
        move |copy: bool| {
            theme::toggle(&mut a, !copy);
            theme::toggle(&mut b, copy);
            if copy { g.hide(); k.show() } else { k.hide(); g.show() }
            w.set_size(WIDTH, TABS + if !copy && lv.visible() { 765 } else { 500 });
            w.redraw();
        }
    };
    show_tab.clone()(false);
    let mut st = show_tab.clone();
    tab_mp4.set_callback(move |_| st(false));
    let mut st = show_tab;
    tab_mkv.set_callback(move |_| st(true));

    // "Abrir com" / dois cliques numa ISO: o arquivo chega como argumento e já fica escolhido
    if let Some(p) = std::env::args_os().nth(1).map(PathBuf::from).filter(|p| p.exists()) {
        mkv.open(p.clone());
        pick.clone()(p);
    }
    let mut pk = pick.clone();
    let (mut d, mut k) = (drop.clone(), mkv.clone());
    win.handle(move |_, ev| {
        let over = match ev {
            Event::DndEnter | Event::DndDrag | Event::DndRelease => true,
            Event::DndLeave | Event::Paste => false,
            _ => return false,
        };
        // o que é solto vai pra aba que está na frente
        let copy = k.group.visible();
        if copy {
            k.hover(over);
        } else {
            d.set_color(if over { hover } else { fill });
            d.redraw();
        }
        if ev == Event::Paste && let Some(p) = dropped_path(&app::event_text()) {
            if copy { k.open(p) } else { pk(p) }
        }
        true
    });

    // o worker chama app::awake() a cada mudança; aqui só espelha o estado nos widgets
    let mut shown = 0; // bytes do log já copiados pro painel
    let mut listed: Option<(PathBuf, Vec<(u32, f64)>)> = None; // títulos que estão na caixa
    let st = shared.0.clone();
    std::thread::spawn(move || {
        if install_target().is_some() && let Some(v) = latest_version().filter(|v| newer(v, env!("CARGO_PKG_VERSION"))) {
            st.lock().unwrap().update = Some(v);
            app::awake();
        }
    });
    while app.wait() {
        // pergunta só fora de uma conversão; se estiver convertendo, fica pra quando acabar
        let pending = { let mut s = shared.0.lock().unwrap(); if s.running { None } else { s.update.take() } };
        if let Some(v) = pending {
            let msg = format!("Saiu a versão {v} do DVD para MP4 (você tem a {}).\nBaixar e atualizar agora?", env!("CARGO_PKG_VERSION"));
            if dialog::choice2_default(&msg, "Agora não", "Atualizar", "") == Some(1) {
                *shared.0.lock().unwrap() = State { msg: format!("Baixando a versão {v}… o app reabre sozinho."), running: true, ..Default::default() };
                let st = shared.0.clone();
                std::thread::spawn(move || {
                    let (target, asset) = install_target().unwrap();
                    let err = update(&target, &asset, &v).unwrap_err();
                    let mut s = st.lock().unwrap();
                    s.running = false;
                    s.msg = err;
                    app::awake();
                });
            }
        }
        mkv.refresh();
        save_label(&mut savebtn);
        let s = shared.0.lock().unwrap();
        // só aceita a lista da fonte escolhida agora (uma leitura antiga pode chegar atrasada)
        let fresh = s.titles.clone().filter(|(p, _)| selected.borrow().as_ref() == Some(p));
        if fresh != listed {
            titlesel.clear();
            if let Some((_, t)) = &fresh {
                let best = longest(t);
                for (i, (n, d)) in t.iter().enumerate() {
                    titlesel.add_choice(&format!("Título {n} — {}{}", clock(*d), if i == best && t.len() > 1 { " (mais longo)" } else { "" }));
                }
                if t.len() > 1 {
                    let all: f64 = t.iter().filter(|x| real_titles(t).contains(&x.0)).map(|x| x.1).sum();
                    titlesel.add_choice(&format!("Todos os títulos — um vídeo só ({})", clock(all)));
                    titlesel.add_choice("Todos os títulos — um vídeo por título");
                    titlesel.set_value(t.len() as i32); // DVD de gravador: cada programa é um título; o comum é querer tudo
                } else {
                    titlesel.set_value(best as i32);
                }
            }
            titlesel.redraw();
            listed = fresh;
        }
        // os trechos são do título em que foram marcados
        let title = listed.as_ref().and_then(|(p, t)| Some((p.clone(), t.get(usize::try_from(titlesel.value()).ok()?)?.0)));
        let spans = title.map(|(p, t)| cuts_of(&p, t)).unwrap_or_default();
        cutinfo.set_label(&if spans.is_empty() { String::new() } else { preview::describe(&spans, 0.0) });
        let ready = listed.as_ref().is_some_and(|(_, t)| !t.is_empty());
        if s.log.len() < shown {
            logbuf.set_text(""); // nova conversão zerou o log
            shown = 0;
        }
        if s.log.len() > shown {
            logbuf.append(&s.log[shown..]);
            shown = s.log.len();
            logview.scroll(logview.count_lines(0, logbuf.length(), true), 0);
        }
        bar.set_value(s.progress);
        bar.set_label(&format!("{:.0}%", s.progress * 100.0));
        status.set_label(&s.msg);
        for b in [&mut iso, &mut dir, &mut drive, &mut savebtn] {
            if s.running { b.deactivate() } else { b.activate() }
        }
        for c in [&mut codec, &mut res, &mut fmt, &mut encsel] {
            if s.running { c.deactivate() } else { c.activate() }
        }
        // marca d'água só com DVD escolhido: o preview mostra um quadro dele
        if ready && !s.running { cutbtn.activate() } else { cutbtn.deactivate() }
        if s.running { side.deactivate() } else { side.activate() }
        if ready && !s.running { titlesel.activate(); go.activate(); wmbtn.activate() } else { titlesel.deactivate(); go.deactivate(); wmbtn.deactivate() }
        if s.running || s.progress > 0.0 { bar.show() } else { bar.hide() }
        if s.running { cancel.show(); go.hide() } else { cancel.hide(); go.show() }
        if !s.running && s.output.is_some() { open.show() } else { open.hide() }
    }
    mkv.finish();
    preview::clean_cache();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn output_names() {
        assert_eq!(output_path(Path::new("/x/Filme.iso"), "", "mp4", None), PathBuf::from("/x/Filme.mp4"));
        assert_eq!(output_path(Path::new("/x/Filme/VIDEO_TS"), "", "mkv", None), PathBuf::from("/x/Filme.mkv"));
        assert_eq!(output_path(Path::new("/x/Filme"), "", "mov", None), PathBuf::from("/x/Filme.mov"));
        assert_eq!(output_path(Path::new("/x/Filme/VIDEO_TS"), "", "mp4", Some(Path::new("/y"))), PathBuf::from("/y/Filme.mp4"));
        assert_eq!(output_path(Path::new("/x/Filme.iso"), " - título 2", "mkv", None), PathBuf::from("/x/Filme - título 2.mkv"));
    }

    fn report(rep: [u32; 3], multi: [u32; 3]) -> String {
        format!("Repeated Fields: Neither: {} Top: {} Bottom: {}\nSingle frame detection: TFF: 9 BFF: 9 Progressive: 9 Undetermined: 0\nMulti frame detection: TFF: {} BFF: {} Progressive: {} Undetermined: 0",
            rep[0], rep[1], rep[2], multi[0], multi[1], multi[2])
    }
    #[test]
    fn classify_kinds() {
        assert_eq!(classify(&report([2000, 0, 0], [0, 0, 2000])).name, "progressivo");
        assert_eq!(classify(&report([601, 200, 200], [1001, 0, 0])).name, "filme telecinado (3:2)");
        assert_eq!(classify(&report([1990, 5, 5], [1900, 0, 100])).name, "entrelaçado");
        assert_eq!(classify("").name, "entrelaçado");
    }

    /// Conversão real: DVD=/caminho [CODEC=0|1|2] [RES=0|1|2] [FMT=0|1|2] [ENC=NVIDIA|CPU|…] cargo test --release -- --ignored --nocapture
    #[test]
    fn video_file_input() {
        let mkv = std::env::temp_dir().join("dvd2mp4-teste.mkv");
        std::fs::write(&mkv, b"x").unwrap();
        assert!(src_args(&mkv, 3).is_empty()); // MKV solto: sem dvdvideo/título
        assert_eq!(src_args(&std::env::temp_dir(), 3), ["-f", "dvdvideo", "-title", "3"]); // pasta VIDEO_TS
        std::fs::rename(&mkv, mkv.with_extension("ISO")).unwrap();
        assert_eq!(src_args(&mkv.with_extension("ISO"), 1)[1], "dvdvideo");
        std::fs::remove_file(mkv.with_extension("ISO")).ok();
    }

    #[test]
    #[ignore]
    fn real_dvd() {
        let state = Mutex::new(State::default());
        CODEC.store(std::env::var("CODEC").map_or(0, |c| c.parse().unwrap()), Ordering::SeqCst);
        *ENC_CHOICE.lock().unwrap() = std::env::var("ENC").map_or("Automático", |e| e.leak());
        FMT.store(std::env::var("FMT").map_or(0, |c| c.parse().unwrap()), Ordering::SeqCst);
        RES.store(std::env::var("RES").map_or(1, |c| c.parse().unwrap()), Ordering::SeqCst);
        DEBLOCK.store(std::env::var("DEBLOCK").is_ok(), Ordering::SeqCst);
        let on = |k: &str, a: &AtomicUsize| a.store(std::env::var(k).map_or(a.load(Ordering::SeqCst), |c| c.parse().unwrap()), Ordering::SeqCst);
        on("MODE", &motor::MODE);
        on("PRESET", &motor::PRESET);
        on("BACKEND", &motor::BACKEND);
        on("FRAME", &motor::FRAME);
        on("ASPECT", &ASPECT);
        motor::NNEDI.store(std::env::var("NNEDI").is_ok(), Ordering::SeqCst);
        motor::FIX.store(std::env::var("NOFIX").is_err(), Ordering::SeqCst);
        let dvd = std::env::var("DVD").unwrap();
        let t = list_titles(Path::new(&dvd));
        if let Ok(logo) = std::env::var("LOGO") {
            let mut w = WM.lock().unwrap();
            w.path = Some(logo.into());
            w.on = true;
        }
        let pick = match std::env::var("TITLE").as_deref() {
            Ok("todos") => Pick::Joined(real_titles(&t)),
            Ok("cada") => Pick::Each(real_titles(&t)),
            Ok(n) => Pick::One(n.parse().unwrap()),
            Err(_) => Pick::One(t[longest(&t)].0),
        };
        // CUTS=10-15,20.5-22 [COPY=1]
        if let (Ok(c), Pick::One(t)) = (std::env::var("CUTS"), &pick) {
            let spans = c.split(',').map(|s| { let (a, b) = s.split_once('-').unwrap(); (a.parse().unwrap(), b.parse().unwrap()) }).collect();
            *CUTS.lock().unwrap() = Cuts { source: Some((dvd.clone().into(), *t)), spans, copy: std::env::var("COPY").is_ok() };
        }
        let out = run(Path::new(&dvd), pick, &state, &AtomicBool::new(false));
        let s = state.lock().unwrap();
        println!("{}\nÚLTIMA MSG: {}", s.log, s.msg);
        let out = out.unwrap();
        println!("SAÍDA: {} ({} MB)", out.display(), std::fs::metadata(&out).unwrap().len() / 1_000_000);
    }

    #[test]
    fn rates_follow_resolution() {
        let a = ["-cq", "19", "-maxrate", "30M", "-bufsize", "60M", "-preset", "p4"];
        assert_eq!(scale_rates(&a, 24.0), ["-cq", "19", "-maxrate", "30000k", "-bufsize", "60000k", "-preset", "p4"]);
        assert_eq!(scale_rates(&a, 12.0)[3], "15000k");
        assert_eq!(scale_rates(&a, 7.5)[3], "9375k");
        assert_eq!(scale(1080), "scale='trunc(1080*dar/2)*2':1080:flags=lanczos,setsar=1,fps=60000/1001");
    }

    #[test]
    fn manual_encoder_never_swaps() {
        // não existe AV1 da Apple: escolha manual tem que dar erro, não cair na CPU
        assert!(pick_encoder(2, "Apple").unwrap_err().contains("Apple"));
    }

    #[test]
    fn settings_roundtrip() {
        let tmp = std::env::temp_dir().display().to_string();
        let logo = std::env::current_exe().unwrap().display().to_string(); // qualquer arquivo que exista
        let base = format!("1\n1\n2\nCPU\n{tmp}\n{logo}\n0.2\n0.5\n0\n1\n");
        let v = env!("CARGO_PKG_VERSION");
        apply_settings(&format!("{base}0\n1\n1\n10\n2\n0\n1\n2\n"));
        assert_eq!(settings_text(), format!("{base}0\n1\n1\n10\n2\n0\n1\n2\n{v}\n")); // logo desligado mas guardado, deblock, QTGMC Placebo na placa…
        for (i, a) in [(0, &motor::MODE), (7, &motor::PRESET), (0, &motor::BACKEND), (0, &motor::FRAME)] {
            a.store(i, Ordering::SeqCst);
        }
        apply_settings(&base); // configuração antiga sem as linhas novas: logo ligado, BWDIF, Slow, Auto, correção ligada
        assert!(WM.lock().unwrap().on);
        assert!(settings_text().ends_with(&format!("\n1\n0\n0\n7\n0\n1\n0\n0\n{v}\n")));
        // inválidos mantêm o padrão
        apply_settings("9\nlixo\n1\nPlacaInexistente\n/pasta/que/nao/existe\n/logo/sumiu.png\n7\n0\n-1\nx\n0\n0\n5\n11\nx\n?\n?\n9\n");
        assert_eq!(settings_text(), format!("1\n1\n1\nCPU\n\n\n0.2\n0.5\n0\n1\n0\n0\n0\n7\n0\n1\n0\n0\n{v}\n"));
        // arquivo de quem usava a v0.5.0: 720p vira 1080p, as outras continuam as mesmas
        for (saved, height) in [(0, 1080), (1, 1080), (2, 1440), (3, 2160)] {
            apply_settings(&format!("0\n{saved}\n0\nAutomático\n"));
            assert_eq!(RESOLUTIONS[RES.load(Ordering::SeqCst)].0, height);
        }
        apply_settings("0\n2\n0\nAutomático\n");
    }

    #[test]
    fn cuda_drops_pix_fmt() {
        let a = ["-c:v", "h264_nvenc", "-pix_fmt", "yuv420p", "-cq", "19"].map(String::from).to_vec();
        assert_eq!(without_pix_fmt(a), ["-c:v", "h264_nvenc", "-cq", "19"]);
        assert!(gpu_deint("VAAPI", 1440, "").is_empty());
        assert_eq!(gpu_deint("NVIDIA", 1440, "")[0].0, "CUDA");
    }

    #[cfg(feature = "embed-ffmpeg")]
    #[test]
    fn embedded_runs() {
        for (name, bytes) in [("ffmpeg", include_bytes!(env!("DVD2MP4_FFMPEG")) as &[u8]), ("dvd2mkv", include_bytes!(env!("DVD2MP4_DVD2MKV")))] {
            let exe = embedded(name, bytes).unwrap();
            #[cfg(unix)] // o recurso é só pro Windows; aqui o teste roda no Linux
            std::fs::set_permissions(&exe, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            assert!(Command::new(&exe).arg("-version").output().unwrap().status.success());
            assert_eq!(embedded(name, bytes), Some(exe)); // segunda vez reaproveita
        }
    }

    #[test]
    fn titles_and_clock() {
        assert_eq!(longest(&[(1, 607.5), (2, 5653.5), (3, 30.0)]), 1);
        assert_eq!(longest(&[]), 0);
        assert_eq!(clock(607.5), "10:07");
        assert_eq!(clock(5653.5), "1:34:13");
    }

    /// Baixa a release `VERSION` por cima de `TARGET` e abre: `TARGET=… VERSION=0.2.0 cargo test real_update -- --ignored`
    #[test]
    #[ignore]
    fn real_update() {
        assert!(latest_version().is_some_and(|v| newer(&v, "0.0.1")));
        let (_, asset) = install_target().unwrap_or_default();
        let asset = if asset.is_empty() { "dvd2mp4-linux-x86_64.AppImage".into() } else { asset };
        let err = update(Path::new(&std::env::var("TARGET").unwrap()), &asset, &std::env::var("VERSION").unwrap());
        panic!("{err:?}");
    }

    /// `DVD=… LOGO=x.png OUT=preview.png cargo test real_preview -- --ignored`
    #[test]
    #[ignore]
    fn real_preview() {
        let dvd = PathBuf::from(std::env::var("DVD").unwrap());
        let t = list_titles(&dvd);
        let (n, d) = t[longest(&t)];
        let out = PathBuf::from(std::env::var("OUT").unwrap());
        let started = std::time::Instant::now();
        std::fs::write(&out, preview_base(&Some((dvd, n, d))).unwrap()).unwrap();
        println!("quadro do DVD: {:?}", started.elapsed());
        let wm = Watermark { path: Some(std::env::var("LOGO").unwrap().into()), on: true, size: 0.15, opacity: 0.7, x: 0.97, y: 0.04 };
        let started = std::time::Instant::now();
        let png = preview_render(&out, &wm).unwrap();
        println!("preview com logo: {:?}", started.elapsed());
        std::fs::write(&out, png).unwrap();
    }

    #[test]
    fn logo_copy_survives() {
        let base = std::env::temp_dir().join("dvd2mp4-teste-keep");
        std::fs::remove_dir_all(&base).ok();
        std::fs::create_dir_all(&base).unwrap();
        let (dir, a, b) = (base.join("logo"), base.join("a.png"), base.join("b.png"));
        std::fs::write(&a, "A").unwrap();
        std::fs::write(&b, "B").unwrap();
        let ka = keep_logo(&dir, &a).unwrap();
        std::fs::remove_file(&a).unwrap(); // original apagado: a cópia continua
        assert_eq!(std::fs::read_to_string(&ka).unwrap(), "A");
        let kb = keep_logo(&dir, &b).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1); // só a última fica
        assert_eq!(std::fs::read_to_string(&kb).unwrap(), "B");
        assert!(keep_logo(&dir, &base.join("sumiu.png")).is_err());
        assert_eq!(std::fs::read_to_string(&kb).unwrap(), "B"); // falha não apaga a anterior
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn svg_logo() {
        let out = std::env::var("SVG_OUT").map_or(std::env::temp_dir().join("dvd2mp4-teste-logo.png"), PathBuf::from);
        svg_to_png(Path::new("ci/dvd2mp4.svg"), &out).unwrap();
        let info = Command::new("ffprobe").args(["-v", "error", "-show_entries", "stream=width,height,pix_fmt", "-of", "csv=p=0"]).arg(&out).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&info.stdout).trim(), "1080,1080,rgba"); // transparente
        if std::env::var("SVG_OUT").is_err() {
            std::fs::remove_file(out).ok();
        }
    }

    #[test]
    fn watermark_graph() {
        let wm = Watermark { path: None, on: true, size: 0.1, opacity: 0.5, x: 1.0, y: 0.0 };
        let g = wm_graph("bwdif,scale=x", ",format=nv12,hwupload", 1440, &wm);
        assert!(g.starts_with("[0:v:0]bwdif,scale=x[v0];[1:v]format=rgba,scale=-1:144,colorchannelmixer=aa=0.50[wm]"), "{g}");
        assert!(g.ends_with("overlay=x=(main_w-overlay_w)*1.0000:y=(main_h-overlay_h)*0.0000,format=nv12,hwupload[vout]"), "{g}");
    }

    /// `DVD=… cargo test real_title_list -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_title_list() {
        let started = std::time::Instant::now();
        let t = list_titles(Path::new(&std::env::var("DVD").unwrap()));
        println!("{} títulos únicos em {:?}: {:?}", t.len(), started.elapsed(), t.iter().map(|x| x.0).collect::<Vec<_>>());
    }

    #[test]
    fn duplicate_titles() {
        // 1..3 e depois os mesmos de novo (como o V141.ISO); o 4 tem a duração do 2 mas outro conteúdo
        let t = [(1, 174.0), (2, 64.0), (3, 195.5), (4, 64.0), (5, 174.0), (6, 64.0), (7, 195.5)];
        let content = |n: u32| match n { 1 | 5 => "a", 2 | 6 => "b", 3 | 7 => "c", _ => "d" };
        let mut calls = 0;
        let u = unique_titles(&t, |n, _| { calls += 1; Some(content(n).into()) });
        assert_eq!(u, [(1, 174.0), (2, 64.0), (3, 195.5), (4, 64.0)]);
        assert_eq!(calls, 7); // cada título no máximo uma vez
        assert_eq!(unique_titles(&t[..2], |_, _| unreachable!()), &t[..2]); // durações diferentes: nem compara
        assert_eq!(unique_titles(&[(1, 9.0), (2, 9.0)], |_, _| None), [(1, 9.0), (2, 9.0)]); // sem quadro: mantém
    }

    #[test]
    fn title_picks() {
        let t = [(1, 2.0), (2, 600.0), (3, 300.0)];
        assert_eq!(real_titles(&t), [2, 3]); // o de 2 s (menu) fica de fora
        assert_eq!(real_titles(&[(1, 1.0)]), [1]);
        assert_eq!(pick_from(&t, 0), Some(Pick::One(1)));
        assert_eq!(pick_from(&t, 3), Some(Pick::Joined(vec![2, 3])));
        assert_eq!(pick_from(&t, 4), Some(Pick::Each(vec![2, 3])));
        assert_eq!(pick_from(&t, 5), None);
        assert_eq!(pick_from(&t, -1), None);
    }

    #[test]
    fn versions() {
        assert!(newer("0.3.0", "0.2.1"));
        assert!(newer("0.10.0", "0.9.9"));
        assert!(!newer("0.2.1", "0.2.1"));
        assert!(!newer("0.2.0", "0.2.1"));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("Input #0, dvdvideo\n  Duration: 00:12:41.76, start: 0.0"), Some(761.76));
        assert_eq!(parse_duration("Duration: N/A, start"), None);
        assert_eq!(parse_duration("Error opening input files: Stream not found"), None);
    }

    /// 40 quadros de filme viram 50 no DVD; desfeitos, têm que durar o mesmo tempo.
    #[test]
    fn film_keeps_duration() {
        let kind = classify("Repeated Fields: Neither: 60 Top: 20 Bottom: 20\nMulti frame detection: TFF: 60 BFF: 0 Progressive: 40 Undetermined: 0");
        assert_eq!(kind.name, "filme telecinado (3:2)");
        let out = tool("ffmpeg")
            .args(["-hide_banner", "-f", "lavfi", "-i", "testsrc2=s=720x480:r=24000/1001:d=4,noise=alls=8:allf=t,telecine=pattern=23"])
            .args(["-vf", &format!("{},fps=60000/1001", kind.filter), "-f", "null", "-"])
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&out.stderr).into_owned();
        let frames = num_after(&log[log.rfind("frame=").unwrap()..], "frame=");
        assert!((235.0..245.0).contains(&frames), "{frames} quadros");
    }

    #[test]
    fn changelog_once() {
        let v = env!("CARGO_PKG_VERSION");
        assert!(CHANGES.starts_with(&format!("v{v}\n")), "falta a versão {v} no MUDANCAS.txt");
        assert_eq!(settings_version(None), None); // primeira instalação: sem pop-up
        assert_eq!(settings_version(Some("1\n0\n")), Some(None)); // veio de uma versão que não anotava
        assert_eq!(settings_version(Some(&settings_text())), Some(Some(v))); // já viu
        assert!(changes_since(None).starts_with(&format!("v{v}")));
        assert!(!changes_since(Some("0.0.1")).is_empty());
        assert_eq!(changes_since(Some(v)), "");
    }

    #[test]
    fn estimates() {
        assert_eq!(eta(20.0), "falta menos de 1 min");
        assert_eq!(eta(12.0 * 60.0), "faltam ~12 min");
        assert_eq!(eta(65.0 * 60.0), "faltam ~1h05");
        assert_eq!(size(850e6), "~850 MB");
        assert_eq!(size(2.34e9), "~2,3 GB");
    }

    #[test]
    fn drop_paths() {
        assert_eq!(dropped_path("file:///home/a/Meu%20DVD.iso\r\nfile:///x"), Some("/home/a/Meu DVD.iso".into()));
        assert_eq!(dropped_path("file:///v/S%C3%A3o%2"), Some("/v/São%2".into()));
        assert_eq!(dropped_path("C:\\DVD\\filme.iso"), Some("C:\\DVD\\filme.iso".into()));
        assert_eq!(dropped_path(""), None);
    }
}
