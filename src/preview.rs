//! Preview com linha do tempo: vê o original ou o resultado, marca os trechos que vão pro vídeo final.
//! O vídeo vem em pedaços de ~2 s feitos sob demanda, guardados em disco e reaproveitados enquanto as opções não mudarem.
use super::*;
use fltk::{draw, enums::Key, group::Group, misc::Tooltip};
use motor::Plan;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};

const VIEW: (i32, i32) = (854, 480);
/// Espaço que o cache pode ocupar (um pedaço processado tem ~150 MB).
const CACHE_MAX: u64 = 3_000_000_000;

pub type Source = (PathBuf, u32, f64);

/// Insere o trecho e junta com os que encostam nele.
fn add_span(spans: &mut Vec<(f64, f64)>, new: (f64, f64)) {
    spans.push(new);
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: Vec<(f64, f64)> = Vec::new();
    for s in spans.drain(..) {
        match out.last_mut() {
            Some(l) if s.0 <= l.1 => l.1 = l.1.max(s.1),
            _ => out.push(s),
        }
    }
    *spans = out;
}

/// Move o começo (`end` falso) ou o fim de um trecho, sem passar do vizinho nem sumir.
fn move_edge(spans: &mut [(f64, f64)], i: usize, end: bool, t: f64, total: f64, frame: f64) {
    if end {
        let next = spans.get(i + 1).map_or(total, |s| s.0);
        spans[i].1 = t.clamp(spans[i].0 + frame, next.max(spans[i].0 + frame));
    } else {
        let prev = if i > 0 { spans[i - 1].1 } else { 0.0 };
        spans[i].0 = t.clamp(prev.min(spans[i].1 - frame), spans[i].1 - frame);
    }
}

/// "Vídeo inteiro" ou "2 trechos: 0:10,00 + 0:05,50 = 0:15,50".
pub fn describe(spans: &[(f64, f64)], total: f64) -> String {
    let sum = clock_ms(spans.iter().map(|s| s.1 - s.0).sum());
    match spans.len() {
        0 => format!("Vídeo inteiro: {}", clock_ms(total)),
        1 => format!("1 trecho: {sum}"),
        n if n <= 5 => format!("{n} trechos: {} = {sum}", spans.iter().map(|s| clock_ms(s.1 - s.0)).collect::<Vec<_>>().join(" + ")),
        n => format!("{n} trechos, total {sum}"),
    }
}

/// Um pedaço pronto: arquivo com quadros RGB crus.
#[derive(Clone)]
struct Chunk {
    file: PathBuf,
    size: (i32, i32),
    frames: usize,
}

#[derive(Default)]
struct Desk {
    /// (opções, pedaço) que a janela quer agora; None fecha a oficina.
    want: Option<(String, usize)>,
    done: HashMap<(String, usize), Chunk>,
    order: Vec<(String, usize)>,
    msg: String,
    info: Option<(motor::Info, Kind)>,
}

const ORIGINAL: &str = "original";

/// Tudo que muda a imagem; mudou, o cache antigo não serve.
fn options_key(processed: bool) -> String {
    if !processed {
        return format!("{ORIGINAL}{}", ASPECT.load(Ordering::SeqCst));
    }
    let i = |a: &AtomicUsize| a.load(Ordering::SeqCst);
    let b = |a: &AtomicBool| a.load(Ordering::SeqCst);
    let deint = if i(&motor::MODE) == 1 { format!("qtgmc{}", i(&motor::PRESET)) } else { "bwdif".into() };
    let nnedi = if b(&motor::NNEDI) { format!("nnedi{}q{}", i(&RES), i(&motor::FRAME)) } else { String::new() };
    let engine = if i(&motor::MODE) == 1 || b(&motor::NNEDI) { format!("b{}c{}", i(&motor::BACKEND), b(&motor::FIX)) } else { String::new() };
    format!("{deint}-{nnedi}-{engine}-d{}a{}", b(&DEBLOCK), i(&ASPECT))
}

fn fps_of(info: &motor::Info) -> f64 {
    info.fps.0 as f64 / info.fps.1 as f64
}

/// Segundos de um pedaço: um número inteiro de quadros da fonte.
fn chunk_len(fps: f64) -> f64 {
    (2.0 * fps).round() / fps
}

fn fit(dar: f64) -> (i32, i32) {
    let w = (VIEW.1 as f64 * dar).min(VIEW.0 as f64);
    ((w / 2.0).round() as i32 * 2, ((w / dar).min(VIEW.1 as f64) / 2.0).round() as i32 * 2)
}

/// Comandos que fazem um pedaço, e o tamanho da imagem. O original só é decodificado: nenhum filtro mexe nos campos.
fn chunk_commands(src: &Source, key: &str, n: usize, info: &motor::Info, kind: &Kind, say: &dyn Fn(&str)) -> Result<(Vec<Command>, (i32, i32)), String> {
    let (input, title, duration) = src;
    let len = chunk_len(fps_of(info));
    let span = Span { start: n as f64 * len, len: Some(len.min(duration - n as f64 * len).max(0.04)) };
    let out = |c: &mut Command, vf: String| { c.args(["-map", "0:v:0", "-vf", &vf, "-pix_fmt", "rgb24", "-f", "rawvideo", "pipe:1"]); };
    let direct = |vf: String| {
        let mut c = tool("ffmpeg");
        c.args(["-v", "error", "-nostdin"]).args(src_args(input, *title)).args(span.args(0.0)).arg("-i").arg(input);
        out(&mut c, vf);
        vec![c]
    };
    if key.starts_with(ORIGINAL) {
        let (w, h) = fit(info.dar());
        return Ok((direct(format!("fps={}/{}:start_time=0,scale={w}:{h}:flags=bilinear", info.fps.0, info.fps.1)), (w, h)));
    }
    let Some(p): Option<Plan> = motor::plan(info, kind, RESOLUTIONS[RES.load(Ordering::SeqCst)].0) else {
        let (w, h) = fit(info.dar());
        let deblock = if DEBLOCK.load(Ordering::SeqCst) { "deblock," } else { "" };
        return Ok((direct(format!("{},{deblock}scale={w}:{h}:flags=bicubic", kind.filter)), (w, h)));
    };
    let probe = p.probe(input, *title, *duration, &AtomicBool::new(false), say)?;
    let (w, h) = fit(p.out.0 as f64 / p.out.1 as f64);
    let [dec, eng] = p.commands(input, *title, span, &probe).ok_or("O motor não foi encontrado.")?;
    let mut c = tool("ffmpeg");
    c.args(["-v", "error", "-f", "yuv4mpegpipe", "-i", "pipe:0"]);
    out(&mut c, format!("scale={w}:{h}:flags=bicubic"));
    Ok((vec![dec, eng, c], (w, h)))
}

fn cache_root() -> PathBuf {
    let var = |k| std::env::var_os(k).map(PathBuf::from);
    // em disco: o /tmp de muitos Linux é memória
    let base = if cfg!(windows) { var("LOCALAPPDATA") } else if cfg!(target_os = "macos") { var("HOME").map(|h| h.join("Library/Caches")) } else { var("XDG_CACHE_HOME").or_else(|| Some(var("HOME")?.join(".cache"))) };
    base.unwrap_or_else(std::env::temp_dir).join("dvd2mp4-preview")
}

/// O que os previews deste processo deixaram, ao fechar o app com um deles aberto.
pub fn clean_cache() {
    let mine = format!("{}-", std::process::id());
    for d in std::fs::read_dir(cache_root()).into_iter().flatten().flatten() {
        if d.file_name().to_string_lossy().starts_with(&mine) {
            std::fs::remove_dir_all(d.path()).ok();
        }
    }
}

/// Faz os pedaços pedidos, o da vez primeiro e depois os próximos. Mudou o pedido, larga o que estava fazendo.
fn workshop(src: Source, desk: Arc<Mutex<Desk>>, state: Arc<Mutex<State>>, dir: PathBuf) {
    let say = |l: &str| log(&state, &format!("Preview: {l}"));
    let tell = |m: String| { desk.lock().unwrap().msg = m; app::awake(); };
    let Some(info) = motor::video_info(&src.0, src.1) else { return tell("Não consegui ler esse título.".into()) };
    // antes da análise: a ordem dos campos só interessa ao processado, e o original já pode aparecer
    let unknown = Kind { name: "analisando…", filter: BWDIF, order: None };
    desk.lock().unwrap().info = Some((info.clone(), unknown));
    app::awake();
    let kind: Arc<Mutex<Option<Kind>>> = Default::default();
    {
        let (k, d, s) = (kind.clone(), desk.clone(), src.clone());
        std::thread::spawn(move || {
            let found = detect(&s.0, s.1, s.2);
            *k.lock().unwrap() = Some(found);
            if let Some(i) = d.lock().unwrap().info.as_mut() { i.1 = found }
            app::awake();
        });
    }
    std::fs::create_dir_all(&dir).ok();
    let chunks = (src.2 / chunk_len(fps_of(&info))).ceil().max(1.0) as usize;
    let mut failed: Option<(String, usize)> = None;
    let mut last_key = String::new();
    loop {
        let job = {
            let d = desk.lock().unwrap();
            let Some((key, n)) = d.want.clone() else { break };
            (n..(n + 3).min(chunks)).map(|i| (key.clone(), i)).find(|j| !d.done.contains_key(j) && failed.as_ref() != Some(j))
        };
        let known = *kind.lock().unwrap();
        let Some((key, n)) = job.filter(|j| j.0.starts_with(ORIGINAL) || known.is_some()) else {
            std::thread::sleep(std::time::Duration::from_millis(15));
            continue;
        };
        if key != last_key {
            say(&if key.starts_with(ORIGINAL) { "original, só decodificação (sem desentrelaçar, corrigir ou ampliar)".into() } else { format!("processado ({key})") });
            last_key = key.clone();
        }
        let stale = || desk.lock().unwrap().want.as_ref().is_none_or(|(k, w)| *k != key || n < *w || n >= w + 3);
        let result = (|| {
            let (cmds, size) = chunk_commands(&src, &key, n, &info, &known.unwrap_or(unknown), &say)?;
            let mut chain = Chain::spawn(cmds)?;
            let errs: Vec<_> = chain.0.iter_mut().map(|c| c.stderr.take().unwrap()).collect();
            let mut out = chain.0.last_mut().unwrap().stdout.take().unwrap();
            let file = dir.join(format!("{key}-{n}.rgb"));
            let text = std::thread::scope(|sc| -> Result<Option<String>, String> {
                let readers: Vec<_> = errs.into_iter().map(|mut e| sc.spawn(move || { let mut s = String::new(); e.read_to_string(&mut s).ok(); s })).collect();
                let mut f = std::fs::File::create(&file).map_err(|e| e.to_string())?;
                let mut buf = vec![0; 1 << 20];
                loop {
                    match out.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => if let Err(e) = std::io::Write::write_all(&mut f, &buf[..k]) { chain.kill(); return Err(format!("Sem espaço para o preview ({e}).")) },
                    }
                    if stale() {
                        chain.kill();
                        return Ok(None);
                    }
                }
                Ok(Some(readers.into_iter().map(|r| r.join().unwrap_or_default()).collect()))
            })?;
            let Some(text) = text else { std::fs::remove_file(&file).ok(); return Ok(None) };
            let frame = size.0 as u64 * size.1 as u64 * 3;
            let frames = (std::fs::metadata(&file).map_or(0, |m| m.len()) / frame) as usize;
            if frames == 0 {
                return Err(format!("Não consegui ler este ponto do vídeo.\n{}", text.lines().last().unwrap_or("")));
            }
            Ok(Some(Chunk { file, size, frames }))
        })();
        let mut d = desk.lock().unwrap();
        match result {
            Ok(Some(c)) => {
                d.msg.clear();
                d.done.insert((key.clone(), n), c);
                d.order.push((key, n));
                // cache cheio: saem os mais antigos
                let bytes = |c: &Chunk| c.frames as u64 * (c.size.0 * c.size.1 * 3) as u64;
                while d.done.values().map(bytes).sum::<u64>() > CACHE_MAX && d.order.len() > 4 {
                    let old = d.order.remove(0);
                    if let Some(c) = d.done.remove(&old) { std::fs::remove_file(c.file).ok(); }
                }
            }
            Ok(None) => {}
            Err(e) => {
                failed = Some((key, n));
                d.msg = e.clone();
                drop(d);
                say(&e);
            }
        }
        app::awake();
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Lê um quadro de um pedaço pronto.
fn read_frame(c: &Chunk, i: usize) -> Option<Vec<u8>> {
    let len = (c.size.0 * c.size.1 * 3) as usize;
    let mut buf = vec![0; len];
    let mut f = std::fs::File::open(&c.file).ok()?;
    f.seek(SeekFrom::Start((i.min(c.frames - 1) * len) as u64)).ok()?;
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

struct Player {
    t: f64,
    playing: bool,
    processed: bool,
    mark: Option<f64>,
    drag: Option<(usize, bool)>,
    shown: Option<(String, usize, usize)>,
    image: Option<(Vec<u8>, (i32, i32))>,
    last: std::time::Instant,
}

/// Abre a janela. `current` diz o título escolhido na janela principal: se trocar, o preview fecha. `changed` avisa que os trechos mudaram.
pub fn window(src: Source, state: Arc<Mutex<State>>, current: impl Fn() -> Option<(PathBuf, u32)> + 'static, changed: impl Fn() + Clone + 'static) {
    let total = src.2;
    {
        let mut c = CUTS.lock().unwrap();
        let this = Some((src.0.clone(), src.1));
        if c.source != this {
            c.source = this;
            c.spans.clear();
        }
    }
    let root = cache_root();
    // sobras de um preview que não fechou direito
    for old in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        if old.metadata().and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok()).is_some_and(|a| a.as_secs() > 86400) {
            std::fs::remove_dir_all(old.path()).ok();
        }
    }
    static OPENED: AtomicUsize = AtomicUsize::new(0);
    let dir = root.join(format!("{}-{}", std::process::id(), OPENED.fetch_add(1, Ordering::SeqCst)));
    let desk: Arc<Mutex<Desk>> = Arc::new(Mutex::new(Desk { want: Some((options_key(false), 0)), msg: "Abrindo…".into(), ..Default::default() }));
    {
        let (s, d) = (src.clone(), desk.clone());
        std::thread::spawn(move || workshop(s, d, state, dir));
    }
    let p = Rc::new(RefCell::new(Player { t: 0.0, playing: false, processed: false, mark: None, drag: None, shown: None, image: None, last: std::time::Instant::now() }));

    let (w, x) = (VIEW.0 + 40, 20);
    let mut win = Window::default().with_size(w, 716).with_label("Preview e cortes");
    let mut view = Frame::new(x, 16, VIEW.0, VIEW.1, "");
    {
        let (p, desk) = (p.clone(), desk.clone());
        view.draw(move |f| {
            draw::draw_rect_fill(f.x(), f.y(), f.w(), f.h(), theme::field());
            let p = p.borrow();
            if let Some((data, (iw, ih))) = &p.image {
                draw::draw_image(data, f.x() + (f.w() - iw) / 2, f.y() + (f.h() - ih) / 2, *iw, *ih, ColorDepth::Rgb8).ok();
            }
            let d = desk.lock().unwrap();
            let waiting = p.shown.is_none();
            if waiting || !d.msg.is_empty() {
                let text = if !d.msg.is_empty() { d.msg.clone() } else if p.processed { "Processando…".into() } else { "Carregando…".into() };
                draw::set_font(Font::Helvetica, 14);
                let (tw, th) = draw::measure(&text, true);
                let (bx, by) = (f.x() + f.w() / 2, f.y() + f.h() - 24 - th);
                draw::set_draw_color(theme::panel());
                draw::draw_rounded_rectf(bx - tw / 2 - 10, by - 6, tw + 20, th + 12, 6);
                draw::set_draw_color(theme::text());
                draw::draw_text2(&text, bx - tw / 2, by, tw, th, Align::Center);
            }
        });
    }
    let mut line = Frame::new(x, 506, VIEW.0, 46, "");
    line.set_tooltip("Clique para ir a um ponto; arraste a ponta de um trecho para ajustar");
    let to_x = move |t: f64, f: &Frame| f.x() + 6 + (t / total * (f.w() - 12) as f64) as i32;
    {
        let p = p.clone();
        line.draw(move |f| {
            draw::set_draw_color(theme::field());
            draw::draw_rounded_rectf(f.x(), f.y(), f.w(), f.h(), 6);
            draw::draw_rect_fill(f.x() + 6, f.y() + 26, f.w() - 12, 8, theme::button());
            let p = p.borrow();
            draw::set_font(Font::Helvetica, 12);
            for &(a, b) in &CUTS.lock().unwrap().spans {
                let (xa, xb) = (to_x(a, f), to_x(b, f).max(to_x(a, f) + 3));
                draw::draw_rect_fill(xa, f.y() + 22, xb - xa, 16, theme::accent());
                draw::draw_rect_fill(xa, f.y() + 18, 2, 24, theme::text());
                draw::draw_rect_fill(xb - 2, f.y() + 18, 2, 24, theme::text());
                let text = clock_ms(b - a);
                let tw = draw::measure(&text, false).0;
                if xb - xa > tw - 10 {
                    draw::set_draw_color(theme::text());
                    draw::draw_text2(&text, (xa + xb - tw) / 2, f.y() + 3, tw, 13, Align::Center);
                }
            }
            if let Some(m) = p.mark {
                draw::draw_rect_fill(to_x(m, f), f.y() + 18, 2, 24, theme::accent());
            }
            let px = to_x(p.t, f);
            draw::draw_rect_fill(px - 1, f.y() + 14, 3, 30, Color::White);
        });
    }
    let mut now = Frame::new(x, 556, VIEW.0, 22, "");
    now.set_align(Align::Inside | Align::Left);
    now.set_label_size(14);
    let button = |x: i32, y: i32, w: i32, text: &str, tip: &str| {
        let mut b = Button::new(x, y, w, 30, None);
        b.set_label(text);
        b.set_tooltip(tip);
        theme::button_style(&mut b);
        b
    };
    let mut play = button(x, 584, 90, "▶ Tocar", "Espaço");
    let mut back = button(x + 98, 584, 44, "◀", "Um quadro para trás (seta esquerda)");
    let mut next = button(x + 146, 584, 44, "▶", "Um quadro para a frente (seta direita)");
    let mut mark_in = button(x + 206, 584, 120, "Marcar início", "Tecla I");
    let mut mark_out = button(x + 334, 584, 110, "Marcar fim", "Tecla O");
    let mut del = button(x + 452, 584, 124, "Remover trecho", "Tira o trecho que está debaixo do cursor");
    let mut clear = button(x + 584, 584, 60, "Limpar", "Tira todos os trechos");
    let side = Group::new(x + 654, 584, 200, 30, None);
    let mut orig = button(x + 654, 584, 98, "Original", "A fonte como ela é, sem nenhum processamento");
    let mut proc_ = button(x + 756, 584, 98, "Processado", "Com as opções escolhidas na janela principal");
    side.end();
    let mut cutmode = Choice::new(x + 60, 626, 330, 30, "Corte:");
    cutmode.add_choice("Exato no quadro (reconverte)|No keyframe (cópia do original\\, sem perda)");
    cutmode.set_value(CUTS.lock().unwrap().copy as i32);
    theme::choice_style(&mut cutmode);
    let mut sum = Frame::new(x + 400, 626, VIEW.0 - 400, 30, "");
    sum.set_align(Align::Inside | Align::Right);
    sum.set_label_size(14);
    let mut hint = Frame::new(x, 664, 700, 36, "Os trechos marcados viram um vídeo só, na ordem. Sem trechos, vai o título inteiro. O preview não tem som.");
    hint.set_align(Align::Inside | Align::Left | Align::Wrap);
    hint.set_label_size(13);
    hint.set_label_color(theme::weak());
    let mut close = button(w - 120, 667, 100, "Pronto", "");
    theme::primary(&mut close);
    win.end();
    Tooltip::set_delay(0.6);
    win.show();

    // tudo que muda trechos passa por aqui
    let update = {
        let (mut line, mut sum, changed) = (line.clone(), sum.clone(), changed);
        move || {
            let c = CUTS.lock().unwrap();
            let approx = if c.copy && !c.spans.is_empty() { " (cada um começa no keyframe anterior)" } else { "" };
            sum.set_label(&format!("{}{approx}", describe(&c.spans, total)));
            drop(c);
            line.redraw();
            changed();
        }
    };
    update.clone()();
    let frame = { let desk = desk.clone(); move || desk.lock().unwrap().info.as_ref().map_or(0.04, |(i, _)| 1.0 / fps_of(i)) };
    // o ponteiro anda de quadro em quadro da fonte: é onde o corte vai cair
    let seek = { let (p, frame, mut line) = (p.clone(), frame.clone(), line.clone()); move |t: f64| {
        let f = frame();
        let mut p = p.borrow_mut();
        p.t = ((t / f).round() * f).clamp(0.0, (total - f).max(0.0));
        p.last = std::time::Instant::now();
        line.redraw();
    } };
    let toggle = { let (p, mut play) = (p.clone(), play.clone()); move || {
        let mut p = p.borrow_mut();
        p.playing = !p.playing;
        p.last = std::time::Instant::now();
        play.set_label(if p.playing { "⏸ Pausar" } else { "▶ Tocar" });
    } };
    let set_in = { let (p, mut line) = (p.clone(), line.clone()); move || { let mut p = p.borrow_mut(); p.mark = Some(p.t); line.redraw(); } };
    let set_out = { let (p, mut update, frame) = (p.clone(), update.clone(), frame.clone()); move || {
        let (t, mark) = { let mut p = p.borrow_mut(); (p.t, p.mark.take()) };
        let end = (t + frame()).min(total); // o quadro que está na tela entra no trecho
        let mut c = CUTS.lock().unwrap();
        // sem início marcado: do fim do trecho anterior (ou do começo) até aqui
        let start = mark.filter(|m| *m < end).unwrap_or_else(|| c.spans.iter().map(|s| s.1).filter(|e| *e < end).fold(0.0, f64::max));
        add_span(&mut c.spans, (start, end));
        drop(c);
        update();
    } };
    let step = { let (p, mut seek, frame) = (p.clone(), seek.clone(), frame.clone()); move |n: f64| { let t = p.borrow().t + n * frame(); seek(t) } };
    { let mut f = toggle.clone(); play.set_callback(move |_| f()); }
    { let mut f = step.clone(); back.set_callback(move |_| f(-1.0)); }
    { let mut f = step.clone(); next.set_callback(move |_| f(1.0)); }
    { let mut f = set_in.clone(); mark_in.set_callback(move |_| f()); }
    { let mut f = set_out.clone(); mark_out.set_callback(move |_| f()); }
    { let (p, mut u) = (p.clone(), update.clone()); del.set_callback(move |_| {
        let t = p.borrow().t;
        CUTS.lock().unwrap().spans.retain(|s| t < s.0 || t >= s.1);
        u();
    }); }
    { let (p, mut u) = (p.clone(), update.clone()); clear.set_callback(move |_| {
        p.borrow_mut().mark = None;
        CUTS.lock().unwrap().spans.clear();
        u();
    }); }
    { let mut u = update.clone(); cutmode.set_callback(move |c| { CUTS.lock().unwrap().copy = c.value() == 1; u(); }); }
    let paint = { let (mut orig, mut proc_) = (orig.clone(), proc_.clone()); move |processed: bool| {
        theme::toggle(&mut orig, !processed);
        theme::toggle(&mut proc_, processed);
    } };
    paint.clone()(false);
    for (b, processed) in [(&mut orig, false), (&mut proc_, true)] {
        let (p, mut paint) = (p.clone(), paint.clone());
        b.set_callback(move |_| {
            // QTGMC e NNEDI precisam do motor; diz agora em vez de falhar em cada pedaço
            if processed && (motor::MODE.load(Ordering::SeqCst) == 1 || motor::NNEDI.load(Ordering::SeqCst)) && let Err(e) = motor::ready() {
                dialog::alert_default(&e);
                return;
            }
            p.borrow_mut().processed = processed;
            paint(processed);
        });
    }
    {
        let (p, mut seek, mut update, frame) = (p.clone(), seek.clone(), update.clone(), frame.clone());
        line.handle(move |f, ev| {
            let at = ((app::event_x() - f.x() - 6) as f64 / (f.w() - 12) as f64 * total).clamp(0.0, total);
            match ev {
                Event::Push => {
                    let near = |t: f64| (to_x(t, f) - app::event_x()).abs() <= 5;
                    let edge = CUTS.lock().unwrap().spans.iter().enumerate().find_map(|(i, s)| if near(s.0) { Some((i, false)) } else if near(s.1) { Some((i, true)) } else { None });
                    p.borrow_mut().drag = edge;
                    if edge.is_none() { seek(at) }
                    true
                }
                Event::Drag => {
                    let drag = p.borrow().drag;
                    seek(at);
                    if let Some((i, end)) = drag {
                        let t = p.borrow().t;
                        move_edge(&mut CUTS.lock().unwrap().spans, i, end, t, total, frame());
                        update();
                    }
                    true
                }
                Event::Released => { p.borrow_mut().drag = None; true }
                _ => false,
            }
        });
    }
    {
        let (mut toggle, mut step, mut set_in, mut set_out) = (toggle.clone(), step.clone(), set_in.clone(), set_out.clone());
        win.handle(move |_, ev| {
            if ev != Event::KeyDown && ev != Event::Shortcut {
                return false;
            }
            match app::event_key() {
                Key::Left => step(-1.0),
                Key::Right => step(1.0),
                k if k == Key::from_char(' ') => toggle(),
                k if k == Key::from_char('i') => set_in(),
                k if k == Key::from_char('o') => set_out(),
                _ => return false,
            }
            true
        });
    }
    { let mut win = win.clone(); close.set_callback(move |_| win.hide()); }

    // relógio: anda, pede o pedaço da vez e mostra o quadro
    let (mut toggle, mut line) = (toggle, line);
    let this = (src.0.clone(), src.1);
    app::add_timeout3(0.0, move |h| {
        if !win.shown() || current().as_ref() != Some(&this) {
            win.hide();
            desk.lock().unwrap().want = None; // a oficina para, mata o que estiver rodando e apaga o cache
            return;
        }
        let (mut pl, d) = (p.borrow_mut(), desk.lock().unwrap());
        let info = d.info.clone();
        drop(d);
        if let Some((info, kind)) = info {
            let fps = fps_of(&info);
            let len = chunk_len(fps);
            let elapsed = pl.last.elapsed().as_secs_f64();
            pl.last = std::time::Instant::now();
            // sem o pedaço pronto o tempo espera, em vez de pular
            if pl.playing && pl.shown.is_some() && pl.drag.is_none() {
                pl.t += elapsed.min(0.25);
                line.redraw();
                if pl.t >= total - 1.0 / fps {
                    pl.t = total - 1.0 / fps;
                    drop(pl);
                    toggle();
                    pl = p.borrow_mut();
                }
            }
            let (key, n) = (options_key(pl.processed), ((pl.t + 1e-6) / len) as usize);
            let mut d = desk.lock().unwrap();
            if d.want.as_ref() != Some(&(key.clone(), n)) {
                d.want = Some((key.clone(), n));
                d.msg.clear();
            }
            let chunk = d.done.get(&(key.clone(), n)).cloned();
            drop(d);
            let part = len.min(total - n as f64 * len).max(0.04);
            let pos = chunk.as_ref().map(|c| (key.clone(), n, (((pl.t - n as f64 * len) / part * c.frames as f64 + 1e-3) as usize).min(c.frames - 1)));
            if pos != pl.shown {
                if let (Some(c), Some(at)) = (&chunk, &pos) && let Some(img) = read_frame(c, at.2) {
                    pl.image = Some((img, c.size));
                }
                pl.shown = pos;
                view.redraw();
            }
            let order = match kind.order { Some("tff") => "TFF", Some("bff") => "BFF", _ => kind.name };
            let height = RESOLUTIONS[RES.load(Ordering::SeqCst)].0;
            let out = motor::plan(&info, &kind, height).map_or(60000.0 / 1001.0, |p| if p.out_fps() < 48.0 { 60000.0 / 1001.0 } else { p.out_fps() });
            now.set_label(&format!("{} / {}    ·    {} ({order})    ·    fonte {:.2} quadros/s → saída {out:.2}", clock_ms(pl.t), clock_ms(total), if kind.filter == BWDIF { "entrelaçado" } else { kind.name }, fps));
        }
        drop(pl);
        app::repeat_timeout3(1.0 / 60.0, h);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_merge_and_sum() {
        let mut v = vec![];
        add_span(&mut v, (30.0, 40.0));
        add_span(&mut v, (0.0, 10.0));
        assert_eq!(v, [(0.0, 10.0), (30.0, 40.0)]);
        assert_eq!(describe(&v, 100.0), "2 trechos: 0:10,00 + 0:10,00 = 0:20,00");
        add_span(&mut v, (5.0, 31.0)); // encosta nos dois: vira um só
        assert_eq!(v, [(0.0, 40.0)]);
        assert_eq!(describe(&[], 61.55), "Vídeo inteiro: 1:01,55");
    }

    #[test]
    fn edges_stop_at_neighbours() {
        let mut v = vec![(10.0, 20.0), (30.0, 40.0)];
        move_edge(&mut v, 0, true, 35.0, 100.0, 0.04);
        assert_eq!(v[0], (10.0, 30.0));
        move_edge(&mut v, 1, false, 90.0, 100.0, 0.04);
        assert!((v[1].0 - 39.96).abs() < 1e-9);
        move_edge(&mut v, 0, false, -5.0, 100.0, 0.04);
        assert_eq!(v[0].0, 0.0);
        move_edge(&mut v, 1, true, 500.0, 100.0, 0.04);
        assert_eq!(v[1].1, 100.0);
    }

    #[test]
    fn view_size() {
        assert_eq!(fit(4.0 / 3.0), (640, 480));
        assert_eq!(fit(16.0 / 9.0), (854, 480));
    }
}
