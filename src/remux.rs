//! Aba "Remuxar em MKV": copia os títulos do DVD pra MKV sem recomprimir. Usa o `dvd2mkv` (ci/dvd2mkv.sh), porque o leitor
//! de DVD do ffmpeg comum joga fora o começo de cada título e parte do som em PCM.
use super::*;
use fltk::{browser::CheckBrowser, group::Group};

/// O que o ffmpeg diz de um título.
#[derive(Debug, PartialEq)]
struct Title {
    secs: f64,
    fps: f64,
    /// codec de cada áudio: o MKV não aceita o PCM no formato do DVD, e as mesmas amostras vão em PCM comum
    audio: Vec<&'static str>,
}

fn parse_title(log: &str) -> Option<Title> {
    let mut t = Title { secs: parse_duration(log)?, fps: 30.0, audio: vec![] };
    for l in log.lines().filter(|l| l.trim_start().starts_with("Stream #0:")) {
        if let Some(f) = l.split(',').find_map(|x| x.trim().strip_suffix(" fps")?.parse().ok()) {
            t.fps = f;
        }
        if l.contains("Audio:") {
            t.audio.push(if !l.contains("pcm_dvd") { "copy" } else if l.contains("s16") { "pcm_s16le" } else { "pcm_s24le" });
        }
    }
    Some(t)
}

fn source(c: &mut Command, input: &Path, n: u32) {
    // trim=0: a célula preta que às vezes abre o título também vai
    c.args(["-f", "dvdvideo", "-trim", "0", "-title", &n.to_string(), "-i"]).arg(input);
}

/// Copia um título. `tick` recebe de 0 a 1 e devolve true pra cancelar. Ok(avisos de leitura do disco).
fn remux(input: &Path, n: u32, aspect: usize, out: &Path, tick: &mut dyn FnMut(f64) -> bool) -> Result<Vec<String>, String> {
    let fail = |why: &str| format!("Não consegui copiar o título {n}:\n{why}");
    let mut c = tool("dvd2mkv");
    c.args(["-hide_banner", "-nostdin"]);
    source(&mut c, input, n);
    let info = c.output().map_err(|e| fail(&format!("o programa de cópia não abriu ({e})")))?;
    let t = parse_title(&String::from_utf8_lossy(&info.stderr)).ok_or(fail("o DVD não pôde ser lido"))?;

    let mut c = tool("dvd2mkv");
    // preindex lê o título antes: capítulos no lugar certo e duração de verdade (a anotada no disco pode mentir)
    c.args(["-hide_banner", "-nostdin", "-loglevel", "level+info", "-nostats", "-stats_period", "0.2", "-progress", "pipe:1", "-preindex", "1"]);
    source(&mut c, input, n);
    c.args(["-map", "0", "-c:v", "copy", "-c:s", "copy"]).args(aspect_args(aspect));
    for (i, codec) in t.audio.iter().enumerate() {
        c.args([&format!("-c:a:{i}"), *codec]);
    }
    let mut child = c.arg("-n").arg(out).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| fail(&e.to_string()))?;
    let (stdout, stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let whole = Mutex::new(None);
    let secs = || whole.lock().unwrap().unwrap_or(t.secs).max(0.1);
    let (mut at, mut cancelled) = (0f64, false);
    let mut warnings = std::thread::scope(|s| {
        let errs = s.spawn(|| {
            let mut v: Vec<String> = Vec::new();
            for l in BufReader::new(stderr).split(b'\n').map_while(Result::ok).map(|l| String::from_utf8_lossy(&l).into_owned()) {
                let mut w = whole.lock().unwrap();
                *w = w.or_else(|| parse_duration(&l));
                drop(w);
                // "Zero check": campo reservado que gravador de mesa preenche; não é defeito
                if let Some((_, m)) = l.split_once("[error] ").or(l.split_once("[fatal] ")) && v.len() < 200 && !m.contains("Zero check failed") {
                    v.push(m.to_string());
                }
            }
            v
        });
        for l in BufReader::new(stdout).lines().map_while(Result::ok) {
            // out_time é o da faixa mais atrasada: com legenda fica parado na última fala, e aí valem os quadros
            let num = |k| l.strip_prefix(k).and_then(|v| v.trim().parse::<f64>().ok());
            at = at.max(num("out_time_us=").map_or(0.0, |us| us / 1e6)).max(num("frame=").map_or(0.0, |f| f / t.fps));
            if !cancelled && tick((at / secs()).min(1.0)) {
                cancelled = true;
                child.kill().ok();
            }
        }
        errs.join().unwrap()
    });
    let status = child.wait().map_err(|e| e.to_string())?;
    if cancelled || !status.success() {
        std::fs::remove_file(out).ok();
        return Err(if cancelled { "Cancelado.".into() } else { fail(warnings.last().map_or("o ffmpeg parou sem dizer por quê", |w| w)) });
    }
    let got = tool("dvd2mkv").args(["-hide_banner", "-nostdin", "-i"]).arg(out).output().ok().and_then(|o| parse_duration(&String::from_utf8_lossy(&o.stderr))).unwrap_or(0.0);
    if got < secs() - 1.0 {
        warnings.push(format!("o título {n} devia ter {} e saiu com {}: o disco pode ter defeito", clock(secs()), clock(got)));
    }
    Ok(warnings)
}

#[derive(Default)]
struct Work {
    input: Option<PathBuf>,
    titles: Vec<(u32, f64)>,
    msg: String,
    progress: f64,
    busy: bool,
    /// está copiando (e não só lendo os títulos)
    copying: bool,
    saved: Vec<PathBuf>,
}

/// A aba: o que ela mostra e o trabalho em andamento.
#[derive(Clone)]
pub struct Tab {
    pub group: Group,
    drop: Frame,
    pick: Button,
    save: Button,
    aspect: Choice,
    list: CheckBrowser,
    bar: Progress,
    status: Frame,
    go: Button,
    stop: Button,
    folder: Button,
    work: Arc<Mutex<Work>>,
    cancel: Arc<AtomicBool>,
    job: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
    shown: Rc<RefCell<(Option<PathBuf>, Vec<(u32, f64)>)>>,
}

impl Tab {
    pub fn new(height: i32) -> Tab {
        let group = Group::new(0, 0, WIDTH, height, None);
        let mut title = Frame::new(0, 12, WIDTH, 34, "DVD → MKV, sem recomprimir");
        title.set_label_size(20);
        title.set_label_color(Color::White);
        let mut note = Frame::new(20, 46, WIDTH - 40, 42, "Só para guardar ou transferir o arquivo. Não é recomendado para o YouTube:\npara subir vídeo, use a aba Converter (MP4).");
        note.set_label_color(theme::accent());
        note.set_label_size(15);
        let mut drop = Frame::new(20, 98, WIDTH - 40, 50, "Arraste aqui a ISO do DVD");
        drop.set_frame(FrameType::RFlatBox);
        drop.set_color(theme::field());
        drop.set_label_size(17);
        drop.set_align(Align::Inside | Align::Wrap | Align::Center);
        let pick = Button::new(20, 160, 150, 36, "📀 Abrir ISO…");
        let save = Button::new(180, 160, WIDTH - 420, 36, "");
        let aspect = aspect_choice(WIDTH - 140, 163, 120);
        let mut list = CheckBrowser::new(20, 207, WIDTH - 40, 153, None);
        list.set_frame(FrameType::RFlatBox);
        list.set_text_size(16);
        let mut bar = Progress::new(20, 370, WIDTH - 40, 22, "");
        bar.set_maximum(1.0);
        bar.set_frame(FrameType::RFlatBox);
        bar.set_color(theme::button());
        bar.set_selection_color(theme::accent().darker());
        bar.set_label_color(Color::White);
        let mut status = Frame::new(20, 396, WIDTH - 40, 54, "Vídeo, áudios, legendas e capítulos vão como estão no disco: é uma cópia, não uma conversão.");
        status.set_align(Align::Inside | Align::Wrap | Align::Center);
        let go = Button::new(20, 456, 120, 30, "▶ Copiar");
        let stop = Button::new(20, 456, 120, 30, "Cancelar");
        let folder = Button::new(150, 456, 200, 30, "Abrir pasta do vídeo");
        group.end();
        let mut t = Tab { group, drop, pick, save, aspect, list, bar, status, go, stop, folder, work: Default::default(), cancel: Default::default(), job: Default::default(), shown: Default::default() };
        t.work.lock().unwrap().msg = t.status.label();
        for b in [&mut t.pick, &mut t.save, &mut t.stop, &mut t.folder] {
            theme::button_style(b);
        }
        theme::primary(&mut t.go);
        t.save.set_callback(|_| choose_out_dir());
        let me = t.clone();
        t.pick.set_callback(move |_| {
            let mut c = dialog::NativeFileChooser::new(dialog::NativeFileChooserType::BrowseFile);
            c.set_filter("ISO de DVD\t*.{iso,ISO}");
            c.show();
            if !c.filename().as_os_str().is_empty() {
                me.open(c.filename());
            }
        });
        let me = t.clone();
        t.go.set_callback(move |_| me.start());
        let flag = t.cancel.clone();
        t.stop.set_callback(move |_| flag.store(true, Ordering::SeqCst));
        let work = t.work.clone();
        t.folder.set_callback(move |_| {
            if let Some(d) = work.lock().unwrap().saved.first().and_then(|p| p.parent()) {
                open_folder(d);
            }
        });
        t
    }

    pub fn hover(&mut self, on: bool) {
        self.drop.set_color(if on { theme::selected() } else { theme::field() });
        self.drop.redraw();
    }

    pub fn open(&self, input: PathBuf) {
        let mut w = self.work.lock().unwrap();
        if w.busy {
            return;
        }
        if is_video_file(&input) {
            w.msg = "Esta aba copia um DVD: escolha a ISO dele.".into();
            return app::awake();
        }
        // a proporção forçada era do disco anterior
        if w.input.as_ref().is_some_and(|old| *old != input) {
            self.aspect.clone().set_value(0);
        }
        *w = Work { input: Some(input.clone()), busy: true, msg: "Lendo os títulos do DVD…".into(), ..Default::default() };
        let work = self.work.clone();
        std::thread::spawn(move || {
            let titles = list_titles(&input);
            let mut w = work.lock().unwrap();
            w.busy = false;
            w.msg = match titles.len() {
                0 => "Não consegui ler isso como DVD.".into(),
                1 => String::new(),
                n => format!("{n} títulos no DVD. Marque os que quer copiar."),
            };
            w.titles = titles;
            app::awake();
        });
        app::awake();
    }

    fn start(&self) {
        let mut w = self.work.lock().unwrap();
        let picked: Vec<(u32, f64)> = w.titles.iter().enumerate().filter(|(i, _)| self.list.checked(*i as i32 + 1)).map(|x| *x.1).collect();
        let Some(input) = w.input.clone().filter(|_| !w.busy) else { return };
        if picked.is_empty() {
            w.msg = "Marque pelo menos um título.".into();
            return app::awake();
        }
        let single = w.titles.len() == 1;
        (w.busy, w.copying, w.progress) = (true, true, 0.0);
        w.saved.clear();
        self.cancel.store(false, Ordering::SeqCst);
        let aspect = self.aspect.value().max(0) as usize;
        let (work, cancel, dest) = (self.work.clone(), self.cancel.clone(), OUT_DIR.lock().unwrap().clone());
        *self.job.lock().unwrap() = Some(std::thread::spawn(move || copy_all(&input, &picked, single, aspect, dest.as_deref(), &work, &cancel)));
    }

    /// Espelha o trabalho nos widgets; chamado a cada volta da janela.
    pub fn refresh(&mut self) {
        let w = self.work.lock().unwrap();
        let now = (w.input.clone(), w.titles.clone());
        if *self.shown.borrow() != now {
            if let Some(p) = &w.input {
                self.drop.set_label(&format!("✔ {}", p.display()));
            }
            self.list.clear();
            let real = real_titles(&w.titles);
            for (n, secs) in &w.titles {
                self.list.add(&format!("Título {n} — {}", clock(*secs)), real.contains(n));
            }
            *self.shown.borrow_mut() = now;
        }
        save_label(&mut self.save);
        self.status.set_label(&w.msg);
        self.bar.set_value(w.progress);
        self.bar.set_label(&format!("{:.0}%", w.progress * 100.0));
        for b in [&mut self.pick, &mut self.save] {
            if w.busy { b.deactivate() } else { b.activate() }
        }
        if w.busy { self.aspect.deactivate() } else { self.aspect.activate() }
        if w.busy || w.titles.is_empty() { self.go.deactivate(); self.list.deactivate() } else { self.go.activate(); self.list.activate() }
        if w.copying { self.stop.show(); self.go.hide() } else { self.stop.hide(); self.go.show() }
        if w.copying || w.progress > 0.0 { self.bar.show() } else { self.bar.hide() }
        if !w.busy && !w.saved.is_empty() { self.folder.show() } else { self.folder.hide() }
    }

    /// Fechou o app no meio: para e apaga o arquivo pela metade.
    pub fn finish(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(j) = self.job.lock().unwrap().take() {
            j.join().ok();
        }
    }
}

fn copy_all(input: &Path, picked: &[(u32, f64)], single: bool, aspect: usize, dest: Option<&Path>, work: &Mutex<Work>, cancel: &AtomicBool) {
    let total: f64 = picked.iter().map(|t| t.1).sum();
    let (mut before, mut saved, mut warnings, mut failed) = (0.0, Vec::new(), Vec::new(), None);
    for &(n, secs) in picked {
        let out = output_path(input, &if single { String::new() } else { format!(" - título {n}") }, "mkv", dest);
        let say = |p: f64| {
            let mut w = work.lock().unwrap();
            w.progress = (before + p * secs) / total;
            w.msg = format!("{} o título {n}…", if p > 0.0 { "Copiando" } else { "Lendo" });
            app::awake();
            cancel.load(Ordering::SeqCst)
        };
        say(0.0);
        match remux(input, n, aspect, &out, &mut |p| say(p)) {
            Ok(w) => (saved.push(out), warnings.extend(w)),
            Err(e) => { failed = Some(e); break }
        };
        before += secs;
    }
    let kept = match saved.as_slice() {
        [] => String::new(),
        [one] => format!("Salvo em:\n{}", one.display()),
        many => format!("{} arquivos salvos em:\n{}", many.len(), many[0].parent().unwrap_or(Path::new("")).display()),
    };
    let mut w = work.lock().unwrap();
    (w.busy, w.copying) = (false, false);
    w.msg = match (failed, warnings.last()) {
        (Some(e), _) => format!("{e}\n{kept}"),
        (None, None) => format!("Pronto! {kept}"),
        (None, Some(last)) => format!("Copiado, mas com {} aviso(s) de leitura: {last}\n{kept}", warnings.len()),
    };
    w.progress = before / total;
    w.saved = saved;
    app::awake();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_streams() {
        let log = "  Duration: 00:01:00.06, start: -0.005333, bitrate: N/A\n  Stream #0:0[0x1e0]: Video: mpeg2video, 720x576, 25 fps, 25 tbr\n  Stream #0:1[0x80](por): Audio: ac3, 48000 Hz\n  Stream #0:2[0xa0](eng): Audio: pcm_dvd, 48000 Hz, stereo, s16, 1536 kb/s\n  Stream #0:3[0xa1]: Audio: pcm_dvd, 48000 Hz, stereo, s32 (24 bit)\n  Stream #0:4[0x20](por): Subtitle: dvd_subtitle";
        assert_eq!(parse_title(log), Some(Title { secs: 60.06, fps: 25.0, audio: vec!["copy", "pcm_s16le", "pcm_s24le"] }));
        assert_eq!(parse_title("Error opening input"), None);
    }

    /// Cópia real (o dvd2mkv tem que estar no PATH): DVD=… OUT=pasta [CANCEL=0.3] [ASPECT=0|1|2] cargo test --release real_copy -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_copy() {
        let var = |k| PathBuf::from(std::env::var_os(k).unwrap());
        let (input, out) = (var("DVD"), var("OUT"));
        let stop: f64 = std::env::var("CANCEL").map_or(2.0, |v| v.parse().unwrap());
        for (n, secs) in list_titles(&input) {
            let p = output_path(&input, &format!(" - título {n}"), "mkv", Some(&out));
            let mut last = 0.0;
            let aspect = std::env::var("ASPECT").map_or(0, |v| v.parse().unwrap());
            let r = remux(&input, n, aspect, &p, &mut |x| { assert!(x >= last); last = x; x >= stop });
            println!("título {n} {secs} {r:?} até {last:.3}, existe {}", p.exists());
        }
    }
}
