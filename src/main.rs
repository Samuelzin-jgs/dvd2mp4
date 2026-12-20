// DVD → MP4 1440p 59,94fps. Toda a conversão é feita pelo ffmpeg (demuxer dvdvideo).
#![windows_subsystem = "windows"]
use eframe::egui;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const DRIVE: &str = "/dev/sr0";
// Escala pra 1440 de altura respeitando o DAR do DVD (4:3 → 1920, 16:9 → 2560) e fixa 59,94fps.
const SCALE: &str = "scale='trunc(1440*dar/2)*2':1440:flags=lanczos,setsar=1,fps=60000/1001";

#[derive(Default)]
struct State {
    msg: String,
    progress: f32,
    running: bool,
    output: Option<PathBuf>,
}

#[derive(Default)]
struct App {
    state: Arc<Mutex<State>>,
    cancel: Arc<AtomicBool>,
}

impl App {
    fn start(&self, input: PathBuf, ctx: egui::Context) {
        self.cancel.store(false, Ordering::SeqCst);
        *self.state.lock().unwrap() = State { msg: "Lendo o DVD…".into(), running: true, ..Default::default() };
        let (state, cancel) = (self.state.clone(), self.cancel.clone());
        std::thread::spawn(move || {
            let result = convert(&input, &state, &cancel, &ctx);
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
            ctx.request_repaint();
        });
    }
}

fn set(state: &Mutex<State>, ctx: &egui::Context, msg: String, progress: f32) {
    let mut s = state.lock().unwrap();
    s.msg = msg;
    s.progress = progress;
    ctx.request_repaint();
}

/// ffmpeg/ffprobe que vêm junto no zip da release; senão o do PATH.
fn tool(name: &str) -> Command {
    let bundled = std::env::current_exe()
        .ok()
        .and_then(|e| Some(e.parent()?.join(name).with_extension(std::env::consts::EXE_EXTENSION)))
        .filter(|p| p.exists());
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut cmd = Command::new(bundled.map_or(name.into(), PathBuf::into_os_string));
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000); // CREATE_NO_WINDOW
    cmd
}

/// Duração (s) de um título, ou None se o título não existe.
fn title_duration(input: &Path, title: u32) -> Option<f64> {
    let out = tool("ffprobe")
        .args(["-v", "error", "-f", "dvdvideo", "-title", &title.to_string(), "-i"])
        .arg(input)
        .args(["-show_entries", "format=duration", "-of", "csv=p=0"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Primeiro número depois de `key` em `text`.
fn num_after(text: &str, key: &str) -> f64 {
    text.rsplit_once(key)
        .and_then(|(_, rest)| rest.split_whitespace().next()?.parse().ok())
        .unwrap_or(0.0)
}

/// Classifica pelo relatório do idet. Na dúvida, entrelaçado: desentrelaçar à toa só amacia,
/// não desentrelaçar deixa pente na imagem.
fn classify(idet: &str) -> (&'static str, &'static str) {
    let multi = idet.rsplit_once("Multi frame detection:").map_or("", |x| x.1);
    let (tff, bff, prog) = (num_after(multi, "TFF:"), num_after(multi, "BFF:"), num_after(multi, "Progressive:"));
    let rep = idet.rsplit_once("Repeated Fields:").map_or("", |x| x.1);
    let (nei, top, bot) = (num_after(rep, "Neither:"), num_after(rep, "Top:"), num_after(rep, "Bottom:"));
    let inter = (tff + bff) / (tff + bff + prog).max(1.0);
    let repeated = (top + bot) / (nei + top + bot).max(1.0);
    if (0.15..0.6).contains(&repeated) {
        // 3:2 pulldown: 2 de cada 5 quadros repetem um campo (~40%)
        ("filme telecinado (3:2)", "fieldmatch,bwdif=deint=interlaced,decimate")
    } else if tff + bff + prog > 0.0 && inter < 0.03 {
        ("progressivo", "null")
    } else {
        ("entrelaçado", "bwdif=mode=send_field:deint=all")
    }
}

/// Roda o idet numa amostra do meio do título.
fn detect(input: &Path, title: u32, duration: f64) -> (&'static str, &'static str) {
    let start = (duration * 0.3).min(300.0);
    let out = tool("ffmpeg")
        .args(["-hide_banner", "-nostdin", "-f", "dvdvideo", "-title", &title.to_string(), "-i"])
        .arg(input)
        .args(["-map", "0:v:0", "-vf", &format!("trim=start={start},idet"), "-frames:v", "2000", "-f", "null", "-"])
        .output();
    classify(&out.map(|o| String::from_utf8_lossy(&o.stderr).into_owned()).unwrap_or_default())
}

/// O filme costuma ser o título mais longo; o título 1 às vezes é só uma vinheta.
fn longest_title(input: &Path) -> Option<(u32, f64)> {
    (1..=99)
        .map_while(|t| title_duration(input, t).map(|d| (t, d)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
}

fn output_path(input: &Path) -> PathBuf {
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
    let mut out = dir.join(format!("{name}.mp4"));
    let mut n = 1;
    while out.exists() {
        n += 1;
        out = dir.join(format!("{name} ({n}).mp4"));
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

fn convert(input: &Path, state: &Mutex<State>, cancel: &AtomicBool, ctx: &egui::Context) -> Result<PathBuf, String> {
    let (title, duration) = longest_title(input)
        .ok_or("Não consegui ler isso como DVD.\nUse uma ISO de DVD, uma pasta VIDEO_TS ou um disco no leitor.")?;
    let out = output_path(input);
    set(state, ctx, format!("Analisando o tipo de gravação (título {title})…"), 0.0);
    let (kind, deint) = detect(input, title, duration);
    let filter = format!("{deint},{SCALE}");
    set(state, ctx, format!("Convertendo título {title} ({:.0} min, {kind})…", duration / 60.0), 0.0);

    let mut child = tool("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-nostats", "-progress", "pipe:1"])
        .args(["-f", "dvdvideo", "-title", &title.to_string(), "-i"])
        .arg(input)
        .args(["-map", "0:v:0", "-map", "0:a:0?", "-vf", &filter])
        .args(["-c:v", "libx264", "-preset", "medium", "-crf", "18", "-pix_fmt", "yuv420p"])
        .args(["-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"])
        .arg(&out)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ffmpeg não encontrado ({e}). Instale o ffmpeg."))?;

    let mut stderr = child.stderr.take().unwrap();
    let errs = std::thread::spawn(move || {
        let mut s = String::new();
        stderr.read_to_string(&mut s).ok();
        s
    });

    for line in BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
        if cancel.load(Ordering::SeqCst) {
            child.kill().ok();
            break;
        }
        if let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.parse::<f64>().ok()) {
            let p = (us / 1e6 / duration).clamp(0.0, 1.0) as f32;
            set(state, ctx, format!("Convertendo título {title} ({kind})… {:.0}%", p * 100.0), p);
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let errs = errs.join().unwrap_or_default();

    if cancel.load(Ordering::SeqCst) {
        std::fs::remove_file(&out).ok();
        return Err("Cancelado.".into());
    }
    if !status.success() {
        std::fs::remove_file(&out).ok();
        let tail: Vec<&str> = errs.lines().rev().take(3).collect();
        return Err(format!("Falhou:\n{}", tail.into_iter().rev().collect::<Vec<_>>().join("\n")));
    }
    Ok(out)
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let running = self.state.lock().unwrap().running;

        if !running {
            if let Some(p) = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf())) {
                self.start(p, ctx.clone());
            }
        }

        egui::CentralPanel::default().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(16.0);
                ui.heading("DVD → MP4 (1440p, 59,94 fps)");
                ui.add_space(16.0);

                ui.add_enabled_ui(!running, |ui| {
                    let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
                    egui::Frame::group(ui.style())
                        .fill(if hovering { ui.visuals().selection.bg_fill } else { ui.visuals().faint_bg_color })
                        .inner_margin(32.0)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(egui::RichText::new("Arraste aqui uma ISO ou pasta do DVD").size(18.0));
                        });
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        let big = |t| egui::Button::new(egui::RichText::new(t).size(16.0));
                        if ui.add(big("📀 Abrir ISO…")).clicked() {
                            if let Some(p) = rfd::FileDialog::new().add_filter("ISO de DVD", &["iso", "ISO"]).pick_file() {
                                self.start(p, ctx.clone());
                            }
                        }
                        if ui.add(big("📁 Abrir pasta…")).clicked() {
                            if let Some(p) = rfd::FileDialog::new().pick_folder() {
                                self.start(p, ctx.clone());
                            }
                        }
                        if Path::new(DRIVE).exists() && ui.add(big("💿 Ler do leitor de DVD")).clicked() {
                            self.start(DRIVE.into(), ctx.clone());
                        }
                    });
                });

                ui.add_space(20.0);
                let s = self.state.lock().unwrap();
                if running || s.progress > 0.0 {
                    ui.add(egui::ProgressBar::new(s.progress).show_percentage());
                }
                ui.label(&s.msg);
                let out = s.output.clone();
                drop(s);
                if running && ui.button("Cancelar").clicked() {
                    self.cancel.store(true, Ordering::SeqCst);
                }
                if let Some(dir) = out.as_deref().and_then(Path::parent) {
                    if !running && ui.button("Abrir pasta do vídeo").clicked() {
                        let opener = if cfg!(windows) { "explorer" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
                        Command::new(opener).arg(dir).spawn().ok();
                    }
                }
            });
        });
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([520.0, 340.0]).with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native("DVD para MP4", options, Box::new(|_| Ok(Box::<App>::default())))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn output_names() {
        assert_eq!(output_path(Path::new("/x/Filme.iso")), PathBuf::from("/x/Filme.mp4"));
        assert_eq!(output_path(Path::new("/x/Filme/VIDEO_TS")), PathBuf::from("/x/Filme.mp4"));
        assert_eq!(output_path(Path::new("/x/Filme")), PathBuf::from("/x/Filme.mp4"));
    }

    fn report(rep: [u32; 3], multi: [u32; 3]) -> String {
        format!("Repeated Fields: Neither: {} Top: {} Bottom: {}\nSingle frame detection: TFF: 9 BFF: 9 Progressive: 9 Undetermined: 0\nMulti frame detection: TFF: {} BFF: {} Progressive: {} Undetermined: 0",
            rep[0], rep[1], rep[2], multi[0], multi[1], multi[2])
    }
    #[test]
    fn classify_kinds() {
        assert_eq!(classify(&report([2000, 0, 0], [0, 0, 2000])).0, "progressivo");
        assert_eq!(classify(&report([601, 200, 200], [1001, 0, 0])).0, "filme telecinado (3:2)");
        assert_eq!(classify(&report([1990, 5, 5], [1900, 0, 100])).0, "entrelaçado");
        assert_eq!(classify("").0, "entrelaçado");
    }
}
