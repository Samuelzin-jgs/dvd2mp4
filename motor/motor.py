"""Motor do dvd2mp4: correção de erros de DVD → QTGMC → deblock → NNEDI3, com VapourSynth.

Lê yuv420p cru no stdin e escreve Y4M (modo run) no stdout; o que vai pro log do app sai no stderr.
Uso: python motor.py modo chave=valor...   modos: info, probe (mede a amostra e valida a placa), run
"""
import ctypes
import json
import os
import re
import sys
import threading
import time

import vapoursynth as vs

import helpers

core = vs.core
PRESETS = ["Draft", "Ultra Fast", "Super Fast", "Very Fast", "Faster", "Fast", "Medium", "Slow", "Slower", "Very Slow", "Placebo"]
# Na placa: NNEDI3 e redução de ruído. A busca de movimento fica na CPU: a da placa é mais lenta (Placebo 165 x 293 fps)
# e acha vetores diferentes, com quadros a 32 dB do resultado da CPU.
CPU_DFT = "dfttest2cpu" if hasattr(core, "dfttest2_cpu") else None
TOOLS = {
    "cpu": {"mv": "mvutensils", "expr": "cranexpr", "nnedi3": "znedi3", "dfttest": CPU_DFT},
    "gpu": {"mv": "mvutensils", "expr": "cranexpr", "nnedi3": "nnedi3vk", "dfttest": "vsfeel" if hasattr(core, "vsfeel") else CPU_DFT},
}
VRAM_MIN = 1 << 30  # QTGMC + NNEDI até 4K usam menos que isso


def expr(clips, expr, *args, **kw):  # mesmos nomes do plugin: o QTGMC chama com expr=
    """cranexpr sem a tabela que ele monta pra até duas imagens de 8 bits: a versão 0.14 lê 4 bytes além do fim dela, e
    isso derrubava o motor em alguns Macs. `x[0,0]` é o mesmo que `x`, mas desliga a tabela."""
    if isinstance(clips, vs.VideoNode) or len(clips) < 2:  # a tabela de uma imagem só (256 bytes) não alcança o fim de uma página
        return core.cranexpr.Expr(clips, expr, *args, **kw)
    fix = lambda t: re.sub(r"(?<![\w.])([a-z])(?![\w.\[!@])", r"\1[0,0]", t, count=1)
    return core.cranexpr.Expr(clips, fix(expr) if isinstance(expr, str) else [fix(t) for t in expr], *args, **kw)


# as expressões do QTGMC também passam por aqui
helpers.get_expr = lambda tools=None: expr


def log(msg):
    print(msg, file=sys.stderr, flush=True)


class Pipe:
    """Clipe lido em ordem do stdin. Os filtros pedem quadros fora de ordem, então os últimos ficam guardados."""
    KEEP = 256

    def __init__(self, w, h, fps, frames=None):
        self.size, self.dims = w * h * 3 // 2, ((w, h), (w // 2, h // 2), (w // 2, h // 2))
        self.lock, self.held, self.next, self.end = threading.Lock(), {}, 0, None
        blank = core.std.BlankClip(width=w, height=h, format=vs.YUV420P8, length=frames or 1 << 24, fpsnum=fps[0], fpsden=fps[1], keep=True)
        self.clip = core.std.ModifyFrame(blank, blank, self.fill)

    def data(self, n):
        with self.lock:
            while self.next <= n and self.end is None:
                d = sys.stdin.buffer.read(self.size)
                if len(d) < self.size:
                    self.end = self.next
                    break
                self.held[self.next] = d
                self.held.pop(self.next - self.KEEP, None)
                self.next += 1
            if not self.held:
                raise RuntimeError("nenhum quadro chegou ao motor")
            # depois do fim, repete o último (só serve de contexto pros filtros temporais)
            return self.held[min(max(n, min(self.held)), self.next - 1)]

    def fill(self, n, f):
        d, out, at = memoryview(self.data(n)), f.copy(), 0
        for p, (w, h) in enumerate(self.dims):
            row, pad = d[at:at + w * h], bytes(out.get_stride(p) - w)
            if pad:  # o VapourSynth alinha as linhas na memória
                row = b"".join(x for y in range(h) for x in (row[y * w:(y + 1) * w], pad))
            ctypes.memmove(out.get_write_ptr(p), bytes(row) if not pad else row, len(row))
            at += w * h
        return out


# ---------------------------------------------------------------- correção de erros

class Fixes:
    """Quadros trocados, sem repetir na conta quando o VapourSynth pede o mesmo de novo."""
    def __init__(self):
        self.blocks, self.fields, self.dups = set(), set(), set()

    def report(self, start, end):
        n = [len([1 for f, _ in s if start <= f < end]) for s in (self.blocks, self.fields, self.dups)]
        return f"Correção: {n[0]} campo(s) com blocos corrompidos, {n[1]} campo(s) trocado(s) inteiro(s), {n[2]} campo(s) repetido(s)/faltando refeitos"


def middle(clip):
    """Cada quadro refeito a partir dos vizinhos: o seguinte levado meio caminho pelo movimento. De um lado só, sem mistura."""
    before, after = clip[0] + clip[:-1], clip[1:] + clip[-1]
    pairs = core.std.Interleave([before, after])
    size = dict(blksize=[16, 16], overlap=[8, 8])
    sup = core.mvu.Super(pairs, pel=2, **size)
    vec = core.mvu.Analyse(sup, delta=1, search=2, searchparam=2)
    # vetores com delta positivo no quadro par apontam pro ímpar seguinte; os ímpares apontariam pro próprio quadro estragado
    return core.mvu.Compensate(pairs, sup, vec, time=50, thsad=10000, thscd1=16320, thscd2=100)[::2]


def per_block(mask, bh):
    """Média de cada macrobloco, sem misturar com os vizinhos."""
    w, h = mask.width // 16, mask.height // bh
    box = core.std.BoxBlur(mask, hradius=7, vradius=bh // 2 - 1)
    return core.resize.Point(box, w, h, src_width=w * 16, src_height=h * bh)


def blow(grid, y):
    """A grade de macroblocos de volta no tamanho da imagem; a sobra de quem não é múltiplo de 16 fica como está."""
    bw, bh = 16, 16 if y.height // grid.height >= 16 else 8
    big = core.resize.Point(grid, grid.width * bw, grid.height * bh)
    return core.std.AddBorders(big, right=y.width - big.width, bottom=y.height - big.height)


def seam(y, grid):
    """Degrau entre linhas vizinhas em cima e embaixo da região marcada: (soma, pontos) de cada lado."""
    m = blow(grid, y)
    out = []
    for side in ("<", ">"):
        edge = expr(m, f"x x[0,1] {side} 1 0 ?", vs.GRAYS)
        out += [core.std.PlaneStats(expr([y, edge], "x x[0,1] - abs y *", vs.GRAYS)), core.std.PlaneStats(edge)]
    return out


def steps(f):
    """Degrau médio de cada lado, dos pares (soma, pontos) de `seam`; lado sem borda (fim da imagem) conta zero."""
    v = [x.props["PlaneStatsAverage"] for x in f]
    return [a / b if b else 0 for a, b in zip(v[::2], v[1::2])]


def correct(clip, tff, fixes):
    """Troca só o que está comprovadamente estragado. Trabalha em cada campo como um vídeo próprio: a ordem não muda."""
    if tff is None:
        streams = [clip]
    else:
        # com a marca de campo o resize desloca a imagem, e a grade de blocos sairia do lugar
        fields = core.std.SeparateFields(clip, tff=tff).std.RemoveFrameProps("_Field")
        streams = [fields[0::2], fields[1::2]]
    bh = 16 if tff is None else 8  # um macrobloco tem 16 linhas no quadro, 8 no campo
    stats, dups, masks = [], [], []
    for s in streams:
        y = core.std.ShufflePlanes(s, 0, vs.GRAY)
        p, n = y[0] + y[:-1], y[1:] + y[-1]
        # ponto fora do intervalo dos vizinhos, onde os vizinhos concordam entre si
        out = expr([y, p, n], "x y z max - y z min x - max 18 y z - abs 2 * + > 255 0 ?")
        grid = per_block(out, bh)
        bad = core.std.Binarize(grid, 90)
        for step in ("Minimum", "Minimum", "Maximum", "Maximum"):  # só faixas de 5 macroblocos ou mais, como as do MPEG-2
            bad = getattr(core.std, step)(bad, coordinates=[0, 0, 0, 1, 1, 0, 0, 0])
        masks.append(bad)
        stats.append(core.std.PlaneStats(bad))
        dups.append(core.std.PlaneStats(y, p))
    out = []
    for k, s in enumerate(streams):
        whole = middle(s)
        y, mc = core.std.ShufflePlanes(s, 0, vs.GRAY), core.std.ShufflePlanes(whole, 0, vs.GRAY)
        # o movimento explica o bloco? então não é defeito
        differs = per_block(expr([y, mc], "x y - abs 18 > 255 0 ?"), bh)
        tight = expr([masks[k], differs], "x y 90 > 255 0 ? min")
        mask = tight.std.Maximum()
        big = blow(mask, y)
        small = core.resize.Point(big, y.width // 2, y.height // 2)
        merged = core.std.MaskedMerge(s, whole, core.std.ShufflePlanes([big, small, small], [0, 0, 0], vs.YUV))

        def patch(n, f, k=k, s=s, merged=merged):
            if not f[0].props["PlaneStatsMax"]:
                return s
            # bloco corrompido tem emenda na borda; movimento rápido que só parece defeito não tem, e o remendo é que criaria uma
            # shortcut: fatia perdida na última linha da imagem não tem emenda embaixo e fica como está; rever se aparecer DVD assim
            before, after = min(steps(f[1:5])), max(steps(f[5:9]))
            if before < 12 or before < after * 1.5:
                return s
            fixes.blocks.add((n, k))
            return merged
        partial = core.std.FrameEval(s, patch, prop_src=[core.std.PlaneStats(mask), *seam(y, tight), *seam(core.std.ShufflePlanes(merged, 0, vs.GRAY), mask)], clip_src=[s, merged])
        around = [dups[k]] + [dups[k][i:] + dups[k][-1] * i for i in range(1, 7)] + [dups[k][0] * i + dups[k][:-i] for i in range(1, 7)]

        def choose(n, f, k=k, s=s, whole=whole, partial=partial):
            if not n:
                return s
            share = f[0].props["PlaneStatsAverage"]
            others = [x.props["PlaneStatsAverage"] for x in f[1:len(streams)]]
            d = [x.props["PlaneStatsDiff"] for x in f[len(streams):]]
            # cópia exata com movimento dos dois lados, e sem outra por perto (padrão de telecine não é erro)
            if d[0] < 1e-4 and d[1] > 4e-3 and d[7] > 4e-3 and min(d[1:]) > 1e-3 and n > 6:
                fixes.dups.add((n, k))
                return whole
            if share > 0.6:
                if others and others[0] < 0.1:  # só um dos campos é de outro lugar
                    fixes.fields.add((n, k))
                    return whole
                return s  # flash: o quadro inteiro muda junto
            return partial if share > 0 else s
        props = [stats[k], *[stats[j] for j in range(len(streams)) if j != k], *around]
        out.append(core.std.FrameEval(s, choose, prop_src=props, clip_src=[s, whole, partial]))
    if tff is None:
        return out[0]
    woven = core.std.DoubleWeave(core.std.Interleave(out), tff=tff)[::2]
    return core.std.CopyFrameProps(woven, clip)


def chroma_shift(clip, px):
    moved = core.resize.Spline36(clip, src_left=px)
    return core.std.ShufflePlanes([clip, moved, moved], [0, 1, 2], vs.YUV)


def average(clip, prop="PlaneStatsAverage"):
    v = [f.props[prop] for f in core.std.PlaneStats(clip).frames(close=True)]
    return sum(v) / len(v)


def blockiness(clip, tff):
    """Degrau nas bordas de 8 em 8 pontos dividido pelo dos outros lugares: 1 = sem quadradinhos."""
    y = core.std.ShufflePlanes(clip, 0, vs.GRAY)
    diff = expr(y, "x x[-1,0] - abs 24 min 8 *")
    grid = average(expr(diff, "X 8 % 0 = x 0 ?")) * 8
    return grid / max(average(expr(diff, "X 8 % 0 = 0 x ?")) * 8 / 7, 1e-4)


def chroma_delay(clip):
    """Quanto a cor está à direita do brilho, em pontos de brilho: onde as bordas de um e do outro mais coincidem."""
    luma = core.resize.Bilinear(core.std.ShufflePlanes(clip, 0, vs.GRAY), clip.width // 2, clip.height // 2)
    edge = lambda c: expr(c, "x[1,0] x[-1,0] - abs 4 - 0 max", vs.GRAYS)
    u, v = (edge(core.std.ShufflePlanes(clip, p, vs.GRAY)) for p in (1, 2))
    y, uv = edge(luma), core.std.Expr([u, v], "x y +")
    pad = 6
    score = {}
    for s in range(-4, 5):
        a = core.std.Crop(y, left=pad, right=pad)
        b = core.std.Crop(uv, left=pad + s, right=pad - s)
        score[s] = average(core.std.Expr([a, b], "x y *"))
    best = max(score, key=score.get)
    if abs(best) == 4 or score[0] <= 0 or score[best] < score[0] * 1.05:
        return 0.0
    l, c, r = score[best - 1], score[best], score[best + 1]
    return round(2 * (best + (l - r) / (2 * (l - 2 * c + r) or 1)), 1)


# ---------------------------------------------------------------- ampliação

def upscale(clip, w, h, bars, crop, backend):
    """Dobra com NNEDI3 enquanto faltar mais que 1,2x e acerta o resto com Spline36; nunca um salto maior que 2x."""
    k = 1
    while h / (clip.height * k) > 1.2 or (w - 2 * bars) / (clip.width * k) > 2:
        k *= 2
    big = clip
    # vsfeel mantém os quadros na placa da subida até o tamanho final: uma ida e uma volta só
    resident = backend == "gpu" and hasattr(core, "vsfeel") and k > 1
    if resident:
        big = core.std.GPUUpload(core.resize.Point(clip, format=vs.YUV420P16))
        nnedi = core.vsfeel.NNEDI3
    else:
        nnedi = core.nnedi3vk.NNEDI3 if backend == "gpu" else core.znedi3.nnedi3
    for i in range(k.bit_length() - 1):
        for _ in range(2):
            big = core.std.Transpose(nnedi(big, field=0 if i else 1, dh=True, nsize=4, nns=3, qual=1))
    shift = -0.5 if k > 1 else 0
    inner = w - 2 * bars
    planes = []
    for p in range(3):
        c = 2 if p else 1
        g = core.std.ShufflePlanes(big, p, vs.GRAY)
        cut = crop * g.height  # tira em cima e embaixo pra encher 16:9
        ratio = g.width / (inner // c)
        # MPEG-2 guarda a cor alinhada à esquerda: mantém esse alinhamento no tamanho novo
        left = shift + (0.25 * (k - ratio) if p else 0)
        planes.append(core.resize.Spline36(g, inner // c, h // c, src_left=left, src_top=shift + cut, src_height=g.height - 2 * cut, format=vs.GRAY8))
    out = core.std.ShufflePlanes(planes, [0, 0, 0], vs.YUV)
    if resident:
        out = core.std.GPUDownload(out)
    if bars:
        out = core.std.AddBorders(out, bars, bars, color=[16, 128, 128])
    return out


# ---------------------------------------------------------------- cadeia

def process(clip, a, backend, fixes=None):
    """A cadeia inteira. Único lugar que decide os filtros; `backend` já vem resolvido (cpu ou gpu)."""
    tff = {"tff": True, "bff": False}.get(a["campo"])
    if a["corrigir"] == "1":
        clip = correct(clip, tff, fixes or Fixes())
        if abs(float(a.get("cor", 0))) >= 0.5:
            clip = chroma_shift(clip, float(a["cor"]))
        if float(a.get("blocos", 1)) > 1.35 and a["deblock"] != "1":
            clip = deblock(clip, tff)
    if tff is not None:
        import qtgmc
        clip = core.std.SetFieldBased(clip, 2 if tff else 1)
        # o fft3dfilter original não existe empacotado: dfttest no lugar (só Very Slow e Placebo tiram ruído)
        denoiser = {"Denoiser": "dfttest"} if TOOLS[backend]["dfttest"] else {"Denoiser": "bm3d"}
        clip = qtgmc.QTGMC(clip, Preset=a["preset"], TFF=tff, FPSDivisor=1, tools=TOOLS[backend], opencl=backend == "gpu", **denoiser)
    if a["deblock"] == "1":
        clip = core.deblock.Deblock(clip, quant=30)
    if a.get("nnedi") == "1":
        clip = upscale(clip, int(a["w"]), int(a["h"]), int(a.get("barras", 0)), float(a.get("corte", 0)), backend)
    return core.std.SetFieldBased(clip, 0)


def deblock(clip, tff):
    """Antes do desentrelaçamento, cada campo sozinho."""
    if tff is None:
        return core.deblock.Deblock(clip, quant=24)
    f = core.deblock.Deblock(core.std.SeparateFields(clip, tff=tff), quant=24)
    return core.std.CopyFrameProps(core.std.DoubleWeave(f, tff=tff)[::2], clip)


def gpu_problem():
    """Por que a placa não serve, ou None."""
    if os.environ.get("DVD2MP4_SEM_GPU"):
        return "desligada por DVD2MP4_SEM_GPU"
    if not hasattr(core, "nnedi3vk"):
        return "plugin nnedi3vk não carregou"
    try:
        core.nnedi3vk.NNEDI3(core.std.BlankClip(width=64, height=64, format=vs.YUV420P8, length=1), field=1, dh=True).get_frame(0)
        info = core.vulkan_device_info
    except Exception as e:
        return f"sem placa Vulkan utilizável ({e})"
    if info["budget"] < VRAM_MIN:
        return f"pouca memória livre na placa ({info['budget'] >> 20} MB)"
    return None


def device():
    try:
        return core.vulkan_device_info["name"]
    except Exception:
        return "placa de vídeo"


def timed(clip, skip=24):
    """(quadros por segundo, clipe com tudo guardado em memória)"""
    frames, t = [], time.time()
    for i, f in enumerate(clip.frames()):
        if i == skip:
            t = time.time()
        frames.append(f)
    fps = max(len(frames) - skip, 1) / max(time.time() - t, 1e-6)
    blank = core.std.BlankClip(clip, length=len(frames), keep=True)
    return fps, core.std.ModifyFrame(blank, blank, lambda n, f: frames[n])


def psnr(a, b):
    import math
    err = sum(average(core.std.Expr([core.std.ShufflePlanes(c, p, vs.GRAY) for c in (a, b)], "x y - dup *", vs.GRAYS)) * w for p, w in ((0, 4), (1, 1), (2, 1))) / 6
    return 99.0 if err < 1e-6 else min(99.0, 10 * math.log10(255 * 255 / err))


def transfer_ms(clip):
    """Ida e volta de um quadro pra placa."""
    trip, t = core.std.GPUDownload(core.std.GPUUpload(clip)), 0
    for n in range(20):
        clip.get_frame(n).close()
        t0 = time.perf_counter()
        trip.get_frame(n).close()
        t += (time.perf_counter() - t0) * (n >= 5)
    return t / 15 * 1000


def probe(a):
    """Mede a amostra e escolhe quem processa. Responde uma linha JSON; o porquê vai pro log."""
    n = int(a["quadros"])
    pipe = Pipe(int(a["sw"]), int(a["sh"]), (30000, 1001), n)
    pipe.data(n - 1)
    clip = core.std.Cache(pipe.clip) if hasattr(core.std, "Cache") else pipe.clip
    out = {"cor": 0.0, "blocos": 1.0, "backend": "cpu", "device": f"CPU ({core.num_threads} threads)"}
    if a["corrigir"] == "1":
        flat = clip if a["campo"] == "prog" else core.std.SeparateFields(clip, tff=a["campo"] == "tff")
        out["cor"], out["blocos"] = chroma_delay(flat), round(blockiness(clip, None), 2)
        log(f"Análise do DVD: cor deslocada {out['cor']:+.1f} px, quadradinhos {out['blocos']:.2f} (corrige a partir de 0,5 px e 1,35)")
    a = a | {"cor": out["cor"], "blocos": out["blocos"]}
    if a["backend"] != "cpu":
        why = gpu_problem()
        if why is None:
            try:
                gfps, gpu = timed(process(clip, a, "gpu"))
                cfps, cpu = timed(process(clip, a, "cpu"))
                db, ms = psnr(gpu, cpu), transfer_ms(gpu)
                limit = float(os.environ.get("DVD2MP4_PSNR", 45))
                log(f"Validação da placa: {db:.1f} dB contra a CPU (mínimo {limit:.0f}), {gfps:.0f} x {cfps:.0f} quadros/s, ida e volta {ms:.2f} ms por quadro")
                out |= {"psnr": round(db, 1), "gpu_fps": round(gfps), "cpu_fps": round(cfps), "ida_volta_ms": round(ms, 2)}
                if db < limit:
                    why = f"resultado diferente demais da CPU ({db:.1f} dB)"
                elif a["backend"] == "auto" and gfps < cfps * 0.95:
                    why = "a CPU é mais rápida com estas opções"
            except Exception as e:
                why = f"a placa falhou ({e})"
        if why is None:
            out |= {"backend": "gpu", "device": device()}
        else:
            log(f"Processando na CPU: {why}")
    print(json.dumps(out), flush=True)


def run(a):
    fps, ratio = (int(a["num"]), int(a["den"])), 1 if a["campo"] == "prog" else 2
    pipe, fixes = Pipe(int(a["sw"]), int(a["sh"]), fps), Fixes()
    clip = process(pipe.clip, a, a["backend"], fixes)
    assert len(clip) == len(pipe.clip) * ratio, "o filtro mudou o número de quadros"
    start, count = int(a.get("pular", 0)) * ratio, int(a.get("quadros", 0)) * ratio
    log(f"Motor: {'progressivo' if ratio == 1 else 'QTGMC ' + a['preset'] + ' ' + a['campo'].upper() + ', bob'}, {a['backend'].upper()}, {core.num_threads} threads, "
        f"correção {'ligada' if a['corrigir'] == '1' else 'desligada'}, {clip.width}x{clip.height}")
    out, t = sys.stdout.buffer, time.time()
    out.write(b"YUV4MPEG2 W%d H%d F%d:%d Ip A0:0 C420mpeg2 XYSCSS=420MPEG2\n" % (clip.width, clip.height, fps[0] * ratio, fps[1]))
    n = start
    for f in (clip[start:start + count] if count else clip[start:]).frames(close=True):
        if pipe.end is not None and n >= pipe.end * ratio:
            break
        out.write(b"FRAME\n")
        for chunk in f.readchunks():
            out.write(chunk)
        n += 1
    out.flush()
    if a["corrigir"] == "1":
        log(fixes.report(start // ratio, n // ratio))
    log(f"Motor: {n - start} quadros em {time.time() - t:.1f} s ({(n - start) / max(time.time() - t, 1e-3):.0f} quadros/s)")
    # lê a folga que sobrou, pro decodificador terminar sem erro; e sai sem esperar os quadros adiantados
    with pipe.lock:
        while sys.stdin.buffer.read(1 << 20):
            pass
    os._exit(0)


if __name__ == "__main__":
    args = dict(x.split("=", 1) for x in sys.argv[2:])
    if args.get("preset") not in PRESETS:
        args["preset"] = "Slow"
    if sys.argv[1] == "info":
        need = [n for n in ("mvu", "znedi3", "zsmooth", "cranexpr", "deblock", "bwdif") if not hasattr(core, n)]
        print(json.dumps({"falta": need, "gpu": gpu_problem() or device()}))
    else:
        {"probe": probe, "run": run}[sys.argv[1]](args)
