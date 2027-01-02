//! Caminho com VapourSynth (QTGMC, correção de DVD, NNEDI): ffmpeg decodifica → motor.py processa → ffmpeg codifica.
//! Só entra quando QTGMC ou NNEDI estão ligados; o BWDIF puro continua num ffmpeg só, em main.rs.
use super::*;
use std::collections::HashMap;
use std::sync::OnceLock;

pub const MODES: [&str; 2] = ["BWDIF", "QTGMC"];
pub const PRESETS: [&str; 11] = ["Draft", "Ultra Fast", "Super Fast", "Very Fast", "Faster", "Fast", "Medium", "Slow", "Slower", "Very Slow", "Placebo"];
/// (nome na janela, valor pro motor)
pub const BACKENDS: [(&str, &str); 3] = [("Automático", "auto"), ("CPU", "cpu"), ("Placa de vídeo", "gpu")];
pub const FRAMES: [&str; 3] = ["Original", "16:9 com barras", "16:9 cortado"];
pub static MODE: AtomicUsize = AtomicUsize::new(0);
pub static PRESET: AtomicUsize = AtomicUsize::new(7); // Slow
pub static BACKEND: AtomicUsize = AtomicUsize::new(0);
/// Quadro do upscale NNEDI: 4:3 fica 4:3, ganha barras ou é cortado em cima e embaixo; nunca estica.
pub static FRAME: AtomicUsize = AtomicUsize::new(0);
pub static FIX: AtomicBool = AtomicBool::new(true);
pub static NNEDI: AtomicBool = AtomicBool::new(false);

/// Quadros a mais antes e depois de um trecho, pros filtros temporais terem vizinhos.
const LEAD: u32 = 12;

/// Pasta do motor (Python + VapourSynth + scripts): dentro do exe no Windows, ao lado do app no Linux, em Resources no Mac.
fn dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("DVD2MP4_MOTOR") {
        return Some(d.into());
    }
    #[cfg(feature = "embed-ffmpeg")]
    return embedded_motor();
    #[cfg(not(feature = "embed-ffmpeg"))]
    {
        let exe = std::env::current_exe().ok()?;
        let here = exe.parent()?;
        [here.join("motor"), here.join("../Resources/motor")].into_iter().find(|d| d.join("motor.py").exists())
    }
}

fn python(mode: &str) -> Option<Command> {
    let d = dir()?;
    let exe = if cfg!(windows) { "python/python.exe" } else { "python/bin/python3" };
    let mut c = quiet(d.join(exe));
    // -E -s: não mistura com um Python instalado no computador; -B: não escreve dentro do app assinado
    c.args(["-E", "-s", "-B", "-X", "utf8"]).arg(d.join("motor.py")).arg(mode);
    Some(c)
}

/// O motor abre neste computador? Ok(placa de vídeo ou por que não há) / Err(explicação).
pub fn ready() -> Result<&'static str, String> {
    static INFO: OnceLock<Result<String, String>> = OnceLock::new();
    let info = INFO.get_or_init(|| {
        let hint = if cfg!(target_os = "macos") { "\nNo Mac, QTGMC e NNEDI precisam do macOS 15 ou mais novo." } else { "" };
        let out = python("info").ok_or("O motor do QTGMC não veio com este app.")?.output().map_err(|e| format!("O motor do QTGMC não abriu ({e}).{hint}"))?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        if !out.status.success() || !text.contains("\"falta\": []") {
            let err = String::from_utf8_lossy(&out.stderr).into_owned();
            return Err(format!("O motor do QTGMC não abriu neste computador.{hint}\n{}", err.lines().last().unwrap_or(text.trim())));
        }
        Ok(json(&text, "gpu").unwrap_or_default())
    });
    info.as_ref().map(String::as_str).map_err(Clone::clone)
}

/// Valor de uma chave no JSON de uma linha que o motor responde.
fn json(text: &str, key: &str) -> Option<String> {
    let v = text.split_once(&format!("\"{key}\": "))?.1;
    Some(match v.strip_prefix('"') {
        Some(s) => s.split('"').next()?.to_string(),
        None => v.split([',', '}']).next()?.trim().to_string(),
    })
}

/// O que o ffmpeg diz do vídeo da fonte.
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    pub w: u32,
    pub h: u32,
    dar: f64,
    pub fps: (u32, u32),
    pub mpeg2: bool,
}

pub fn parse_info(log: &str) -> Option<Info> {
    let line = log.lines().find(|l| l.contains("Video:"))?;
    let (w, h) = line.split([' ', ',']).find_map(|t| {
        let (w, h) = t.split_once('x')?;
        Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)).filter(|s| s.0 >= 16 && s.1 >= 16)
    })?;
    let dar = line.split_once("DAR ").and_then(|(_, r)| {
        let (a, b) = r.split([']', ',', ' ']).next()?.split_once(':')?;
        Some(a.parse::<f64>().ok()? / b.parse::<f64>().ok()?)
    });
    let fps = line.split(',').find_map(|t| t.trim().strip_suffix(" fps")?.parse::<f64>().ok()).unwrap_or(29.97);
    // 29.97, 59.94 e 23.98 são arredondamentos de n*1000/1001
    let n = fps.ceil() as u32;
    let fps = if fps.fract() == 0.0 { (n, 1) } else if (fps - n as f64 / 1.001).abs() < 0.01 { (n * 1000, 1001) } else { ((fps * 1000.0).round() as u32, 1000) };
    Some(Info { w, h, dar: dar.unwrap_or(w as f64 / h as f64), fps, mpeg2: line.contains("mpeg2video") })
}

impl Info {
    /// Proporção da imagem: a escolhida na janela ou, no automático, a do disco.
    pub fn dar(&self) -> f64 {
        [self.dar, 4.0 / 3.0, 16.0 / 9.0][ASPECT.load(Ordering::SeqCst)]
    }
}

pub fn video_info(input: &Path, title: u32) -> Option<Info> {
    let out = tool("ffmpeg").args(["-hide_banner", "-nostdin"]).args(src_args(input, title)).arg("-i").arg(input).output().ok()?;
    parse_info(&String::from_utf8_lossy(&out.stderr))
}

/// Escolha das etapas, feita num lugar só. `None` em `plan()` = o caminho clássico de um ffmpeg.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// tff, bff (QTGMC) ou prog (o motor só corrige/amplia)
    campo: &'static str,
    /// filtro do ffmpeg antes do motor (filme: desfaz o 3:2; BWDIF com NNEDI: o BWDIF)
    pre: String,
    fps: (u32, u32),
    src: (u32, u32),
    pub out: (u32, u32),
    bars: u32,
    crop: f64,
    pub nnedi: bool,
    pub fix: bool,
    deblock: bool,
    preset: &'static str,
}

/// (largura, barra de cada lado, fração cortada em cima e embaixo) pra altura `h`.
fn frame(h: u32, dar: f64, mode: usize) -> (u32, u32, f64) {
    let even = |x: f64| (x / 2.0) as u32 * 2;
    let (own, wide) = (even(h as f64 * dar), even(h as f64 * 16.0 / 9.0));
    match FRAMES[mode] {
        "16:9 com barras" if own < wide => (wide, (wide - own) / 4 * 2, 0.0),
        "16:9 cortado" if own < wide => (wide, 0, (1.0 - dar * 9.0 / 16.0) / 2.0),
        _ => (own, 0, 0.0),
    }
}

pub fn plan(info: &Info, kind: &Kind, height: u32) -> Option<Plan> {
    let (qtgmc, nnedi) = (MODE.load(Ordering::SeqCst) == 1 && kind.filter == BWDIF, NNEDI.load(Ordering::SeqCst));
    if !qtgmc && !nnedi {
        return None;
    }
    let (campo, pre, fps) = if qtgmc {
        (kind.order.unwrap_or("tff"), String::new(), info.fps)
    } else if kind.filter == BWDIF {
        ("prog", format!("{BWDIF},"), (info.fps.0 * 2, info.fps.1))
    } else if kind.filter == "null" {
        ("prog", String::new(), info.fps)
    } else {
        ("prog", format!("{},", kind.filter), (24000, 1001))
    };
    let (w, bars, crop) = frame(height, info.dar(), if nnedi { FRAME.load(Ordering::SeqCst) } else { 0 });
    Some(Plan {
        campo,
        // depois do BWDIF não dá mais pra corrigir campo por campo
        fix: FIX.load(Ordering::SeqCst) && info.mpeg2 && !pre.starts_with(BWDIF),
        pre,
        fps,
        src: (info.w, info.h),
        out: (w, height),
        bars,
        crop,
        nnedi,
        deblock: DEBLOCK.load(Ordering::SeqCst),
        preset: PRESETS[PRESET.load(Ordering::SeqCst)],
    })
}

/// Resposta do motor pra amostra: quem processa e os números que vão pro relatório.
#[derive(Clone, Debug, Default)]
pub struct Probe {
    pub backend: String,
    args: Vec<String>,
    pub report: String,
}

/// Rede de segurança: um defeito do cranexpr (contornado em motor.py) derrubava o motor em alguns Macs, quase sempre na correção.
pub const CRASH: &str = "O motor caiu";
pub const NO_FIX: &str = "Aviso: o motor caiu com a correção de erros do DVD ligada; refazendo sem ela.";

/// Morto por sinal (falha de memória), não um erro que o motor relatou.
pub fn crashed(status: std::process::ExitStatus) -> bool {
    !status.success() && status.code().is_none()
}

impl Probe {
    pub fn without_fix(&mut self) {
        self.args.push("corrigir=0".into()); // o último valor é o que vale
        self.report += ", refeito sem a correção de erros";
    }
}

/// Um trecho da fonte em segundos; `len` None = até o fim.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Span {
    pub start: f64,
    pub len: Option<f64>,
}

impl Span {
    /// `-ss` e `-t` antes do -i, com `lead` segundos de folga dos dois lados.
    pub fn args(&self, lead: f64) -> Vec<String> {
        let mut v = Vec::new();
        let start = (self.start - lead).max(0.0);
        if start > 0.0 {
            v.extend(["-ss".into(), format!("{start:.6}")]);
        }
        if let Some(l) = self.len {
            v.extend(["-t".into(), format!("{:.6}", self.start - start + l + lead)]);
        }
        v
    }
}

impl Plan {
    /// Quadros por segundo que saem do motor.
    pub fn out_fps(&self) -> f64 {
        self.fps.0 as f64 / self.fps.1 as f64 * if self.campo == "prog" { 1.0 } else { 2.0 }
    }

    pub fn summary(&self) -> String {
        let deint = match self.campo {
            "prog" if self.pre.starts_with(BWDIF) => "BWDIF (na CPU, antes do NNEDI)".into(),
            "prog" => "sem desentrelaçar".into(),
            c => format!("QTGMC {} ({}, bob)", self.preset, c.to_uppercase()),
        };
        format!("{deint}, correção de DVD {}, saída {:.2} quadros/s", if self.fix { "ligada" } else { "desligada" }, self.out_fps())
    }

    fn decode(&self, input: &Path, title: u32, span: Span) -> Command {
        let mut c = tool("ffmpeg");
        c.args(["-hide_banner", "-loglevel", "error", "-nostdin"])
            .args(src_args(input, title))
            .args(span.args(self.lead()))
            .arg("-i")
            .arg(input)
            // cadência constante: quadro que faltar no disco vira repetido, que a correção refaz
            .args(["-map", "0:v:0", "-vf", &format!("{}fps={}/{}:start_time=0", self.pre, self.fps.0, self.fps.1)])
            .args(["-pix_fmt", "yuv420p", "-f", "rawvideo", "pipe:1"]);
        c
    }

    fn lead(&self) -> f64 {
        LEAD as f64 * self.fps.1 as f64 / self.fps.0 as f64
    }

    fn args(&self) -> Vec<String> {
        let b = |x| u8::from(x);
        vec![
            format!("sw={}", self.src.0), format!("sh={}", self.src.1), format!("num={}", self.fps.0), format!("den={}", self.fps.1),
            format!("campo={}", self.campo), format!("preset={}", self.preset), format!("corrigir={}", b(self.fix)), format!("deblock={}", b(self.deblock)),
            format!("nnedi={}", b(self.nnedi)), format!("w={}", self.out.0), format!("h={}", self.out.1), format!("barras={}", self.bars), format!("corte={}", self.crop),
        ]
    }

    /// Mede uma amostra e valida a placa contra a CPU. Guardado: a mesma escolha no mesmo título não mede de novo.
    pub fn probe(&self, input: &Path, title: u32, duration: f64, cancel: &AtomicBool, log: &dyn Fn(&str)) -> Result<Probe, String> {
        static DONE: Mutex<Option<HashMap<String, Probe>>> = Mutex::new(None);
        let choice = BACKENDS[BACKEND.load(Ordering::SeqCst)].1;
        let key = format!("{input:?} {title} {choice} {:?}", self.args());
        if let Some(p) = DONE.lock().unwrap().get_or_insert_default().get(&key) {
            return Ok(p.clone());
        }
        ready()?;
        const N: u32 = 60;
        let span = Span { start: (duration * 0.3).min(300.0), len: None };
        let mut dec = self.decode(input, title, span);
        // -frames:v vale pra saída, que é o último argumento
        let mut args: Vec<_> = dec.get_args().map(|a| a.to_os_string()).collect();
        args.splice(args.len() - 1..args.len() - 1, ["-frames:v".into(), N.to_string().into()]);
        let program = dec.get_program().to_os_string();
        dec = quiet(program);
        let mut dec = dec.args(args).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
        let mut engine = python("probe").ok_or("motor não encontrado")?
            .args(self.args())
            .args([format!("backend={choice}"), format!("quadros={N}")])
            .stdin(dec.stdout.take().unwrap())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        // a resposta são poucas linhas: cabe no pipe sem precisar ler durante a espera
        while matches!(engine.try_wait(), Ok(None)) {
            if cancel.load(Ordering::SeqCst) {
                engine.kill().ok();
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let out = engine.wait_with_output().map_err(|e| e.to_string())?;
        dec.kill().ok();
        dec.wait().ok();
        if cancel.load(Ordering::SeqCst) {
            return Err("Cancelado.".into());
        }
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        if crashed(out.status) && self.fix {
            log(NO_FIX);
            let mut p = Plan { fix: false, ..self.clone() }.probe(input, title, duration, cancel, log)?;
            p.without_fix();
            return Ok(p);
        }
        if !out.status.success() {
            return Err(format!("O motor falhou na amostra:\n{}", err.lines().last().unwrap_or("")));
        }
        err.lines().for_each(log);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let get = |k| json(&text, k).unwrap_or_default();
        let mut report = format!("{} ({})", get("backend").to_uppercase(), get("device"));
        if !get("psnr").is_empty() {
            report += &format!(", validação {} dB, placa {} x CPU {} quadros/s, ida e volta {} ms", get("psnr"), get("gpu_fps"), get("cpu_fps"), get("ida_volta_ms"));
        }
        let p = Probe { backend: get("backend"), args: vec![format!("cor={}", get("cor")), format!("blocos={}", get("blocos"))], report };
        DONE.lock().unwrap().get_or_insert_default().insert(key, p.clone());
        Ok(p)
    }

    /// Decodificador e motor, prontos pra ligar num ffmpeg que lê Y4M do stdin.
    pub fn commands(&self, input: &Path, title: u32, span: Span, probe: &Probe) -> Option<[Command; 2]> {
        let fps = self.fps.0 as f64 / self.fps.1 as f64;
        let mut engine = python("run")?;
        engine.args(self.args()).args(&probe.args).arg(format!("backend={}", probe.backend));
        let skip = (span.start.min(self.lead()) * fps).round();
        engine.args([format!("pular={skip}"), format!("quadros={}", span.len.map_or(0.0, |l| (l * fps).round()))]);
        Some([self.decode(input, title, span), engine])
    }
}

/// Processos ligados um no outro; o último é quem interessa ler. Todos morrem juntos.
pub struct Chain(pub Vec<std::process::Child>);

impl Chain {
    pub fn spawn(cmds: Vec<Command>) -> Result<Chain, String> {
        let mut chain = Chain(Vec::new());
        for mut c in cmds {
            if let Some(prev) = chain.0.last_mut() {
                c.stdin(prev.stdout.take().unwrap());
            }
            let child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("{} não abriu ({e}).", c.get_program().to_string_lossy()))?;
            chain.0.push(child);
        }
        Ok(chain)
    }

    pub fn kill(&mut self) {
        self.0.iter_mut().for_each(|c| { c.kill().ok(); });
    }
}

impl Drop for Chain {
    fn drop(&mut self) {
        self.kill();
        self.0.iter_mut().for_each(|c| { c.wait().ok(); });
    }
}

/// O motor compactado dentro do exe do Windows, extraído uma vez pra %LOCALAPPDATA%\dvd2mp4.
#[cfg(feature = "embed-ffmpeg")]
fn embedded_motor() -> Option<PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        const MOTOR: &[u8] = include_bytes!(env!("DVD2MP4_MOTOR_TGZ"));
        let base = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("dvd2mp4");
        let dir = base.join(format!("motor-{}-{}", env!("CARGO_PKG_VERSION"), MOTOR.len()));
        if !dir.exists() {
            // extrai ao lado e renomeia: nunca fica um motor pela metade
            let tmp = base.join("motor.tmp");
            std::fs::remove_dir_all(&tmp).ok();
            std::fs::create_dir_all(&tmp).ok()?;
            // o tar do Windows (10 em diante); pelo caminho inteiro, porque o do Git não entende C:\
            let tar = std::env::var_os("SystemRoot").map(|r| PathBuf::from(r).join("System32/tar.exe")).filter(|t| t.exists()).unwrap_or("tar".into());
            let mut child = quiet(tar).args(["-xzf", "-", "-C"]).arg(&tmp).stdin(Stdio::piped()).spawn().ok()?;
            let sent = std::io::Write::write_all(&mut child.stdin.take()?, MOTOR);
            if !child.wait().ok()?.success() || sent.is_err() {
                std::fs::remove_dir_all(&tmp).ok();
                return None;
            }
            std::fs::rename(tmp.join("motor"), &dir).ok()?;
            for old in std::fs::read_dir(&base).ok()?.flatten().map(|e| e.path()) {
                if old != dir && old.file_name().is_some_and(|n| n.to_string_lossy().starts_with("motor")) {
                    std::fs::remove_dir_all(old).ok();
                }
            }
        }
        Some(dir)
    }).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_info() {
        let i = parse_info("  Stream #0:0: Video: mpeg2video (Main), yuv420p(tv, top first), 720x480 [SAR 8:9 DAR 4:3], 29.97 fps, 29.97 tbr, 1k tbn").unwrap();
        assert_eq!((i.w, i.h, i.fps, i.mpeg2), (720, 480, (30000, 1001), true));
        assert!((i.dar - 4.0 / 3.0).abs() < 1e-9);
        assert_eq!(parse_info("Video: h264, yuv420p, 720x576, 25 fps").unwrap().fps, (25, 1));
        assert_eq!(parse_info("Video: h264, yuv420p, 720x480, 23.98 fps").unwrap().fps, (24000, 1001));
        assert_eq!(parse_info("nada"), None);
    }

    #[test]
    fn frames_never_stretch() {
        assert_eq!(frame(1440, 4.0 / 3.0, 0), (1920, 0, 0.0));
        assert_eq!(frame(1440, 4.0 / 3.0, 1), (2560, 320, 0.0));
        let (w, bars, crop) = frame(1440, 4.0 / 3.0, 2);
        assert!((w, bars) == (2560, 0) && (crop - 0.125).abs() < 1e-9); // sobram 75% da altura: 4:3 → 16:9
        for m in 0..3 {
            assert_eq!(frame(1080, 16.0 / 9.0, m), (1920, 0, 0.0)); // já é 16:9: nada muda
        }
    }

    #[test]
    fn spans() {
        assert!(Span { start: 0.0, len: None }.args(0.4).is_empty());
        assert_eq!(Span { start: 10.0, len: Some(2.0) }.args(0.5), ["-ss", "9.500000", "-t", "3.000000"]);
        assert_eq!(Span { start: 0.2, len: Some(2.0) }.args(0.5), ["-t", "2.700000"]); // sem folga antes do começo
    }

    #[test]
    fn answers() {
        let t = r#"{"cor": 0.0, "backend": "gpu", "device": "RTX (3060), 12"}"#;
        assert_eq!((json(t, "cor").unwrap(), json(t, "backend").unwrap(), json(t, "device").unwrap()), ("0.0".into(), "gpu".into(), "RTX (3060), 12".into()));
        assert_eq!(json(t, "psnr"), None);
    }
}
