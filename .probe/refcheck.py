#!/usr/bin/env python3
"""Scratch reference checker: translate std function bodies to Python and diff
against the values the PWE runtime produced (see zz_sweep.rs)."""
import math
import re
import sys

TOL = 1e-9


def pwe_round(x):
    # Rust f64::round: half away from zero.
    return math.floor(x + 0.5) if x >= 0 else math.ceil(x - 0.5)


ENV = {
    "max": lambda a, b: a if a > b else b,
    "min": lambda a, b: a if a < b else b,
    "abs": abs,
    "sqrt": math.sqrt,
    "pow": lambda a, b: a ** b,
    "exp": math.exp,
    "ln": math.log,
    "log": math.log,
    "log10": math.log10,
    "log2": math.log2,
    "sin": math.sin,
    "cos": math.cos,
    "tan": math.tan,
    "asin": math.asin,
    "acos": math.acos,
    "atan": math.atan,
    "atan2": math.atan2,
    "hypot": math.hypot,
    "round": pwe_round,
    "floor": math.floor,
    "ceil": math.ceil,
    "sign": lambda x: 0.0 if x == 0 else (1.0 if x > 0 else -1.0),
    "sinh": math.sinh,
    "cosh": math.cosh,
    "tanh": math.tanh,
    "fmod": math.fmod,
}


def split_args(s):
    out, depth, cur = [], 0, ""
    for ch in s:
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        if ch == "," and depth == 0:
            out.append(cur.strip())
            cur = ""
        else:
            cur += ch
    if cur.strip():
        out.append(cur.strip())
    return out


def translate(expr, params):
    """PWE expression -> Python expression string."""
    e = expr.strip()
    # if(cond, a, b) -> (a if cond else b), innermost first
    while True:
        m = None
        for mm in re.finditer(r"\bif\s*\(", e):
            m = mm
            break
        if not m:
            break
        start = m.end() - 1
        depth = 0
        for i in range(start, len(e)):
            if e[i] == "(":
                depth += 1
            elif e[i] == ")":
                depth -= 1
                if depth == 0:
                    end = i
                    break
        else:
            raise ValueError("unbalanced if")
        args = split_args(e[start + 1 : end])
        if len(args) != 3:
            raise ValueError(f"if arity {len(args)}")
        cond, a, b = (translate(x, params) for x in args)
        e = e[: m.start()] + f"(({a}) if ({cond}) else ({b}))" + e[end + 1 :]
    # % -> fmod
    e = re.sub(r"([^%]*?)\s*%\s*([^%]*?)(?=$|[-+*/%(),]|\bif\b)", r"fmod(\1, \2)", e)
    # bare identifiers that are params stay; builtins map by name already
    return e


def compile_fn(name, params, body):
    lines = [l.strip() for l in body.strip().split("\n") if l.strip()]
    env = dict(ENV)
    py_params = [f"a{i}" for i in range(len(params))]
    for p, pp in zip(params, py_params):
        env[p] = pp
    if len(lines) == 1 and not lines[0].startswith("let ") and not lines[0].startswith("return"):
        expr = translate(lines[0], params)
    else:
        # let-chain + return
        subst = {}
        ret = None
        for l in lines:
            if l.startswith("let "):
                mm = re.match(r"let\s+(\w+)\s*=\s*(.*)$", l)
                v, ex = mm.group(1), mm.group(2)
                t = translate(ex, params)
                for k, v2 in subst.items():
                    t = re.sub(rf"\b{k}\b", f"({v2})", t)
                subst[v] = t
            elif l.startswith("return "):
                ret = l[len("return ") :]
            else:
                raise ValueError(f"unhandled line {l!r}")
        if ret is None:
            raise ValueError("no return")
        expr = translate(ret, params)
        for k, v2 in subst.items():
            expr = re.sub(rf"\b{k}\b", f"({v2})", expr)
    src = f"lambda {', '.join(py_params)}: ({expr})"
    try:
        fn = eval(src, env)  # noqa: S307
    except Exception as ex:  # noqa: BLE001
        raise ValueError(f"{src}: {ex}") from ex
    return fn


def parse_std(path):
    s = open(path, encoding="utf-8").read()
    out = []
    i = 0
    while True:
        i = s.find("funcs", i)
        if i < 0:
            break
        j = s.find("{", i)
        depth, k = 0, j
        while k < len(s):
            if s[k] == "{":
                depth += 1
            elif s[k] == "}":
                depth -= 1
                if depth == 0:
                    break
            k += 1
        body = s[j + 1 : k]
        cur, txt = None, []
        for line in body.split("\n"):
            if line.startswith("  ") and not line.startswith("   "):
                if cur:
                    out.append((cur, "\n".join(txt)))
                cur, txt = line.strip(), []
            elif cur is not None:
                txt.append(line)
        if cur:
            out.append((cur, "\n".join(txt)))
        i = k + 1
    return out


def decl_parts(decl):
    m = re.match(r"(\w+)\s*\(([^)]*)\)\s*\{", decl)
    if not m:
        return None
    params = [p.strip() for p in m.group(2).split(",") if p.strip()]
    return m.group(1), params


PROBES = [1.0, 2.0, 0.5, 3.0, 10.0, 1.5, 0.25, 4.0, 100.0, 0.001]


def main():
    got = {}
    for line in open(sys.argv[1], encoding="utf-8"):
        line = line.strip()
        if "|" not in line:
            continue
        parts = line.split("|")
        if len(parts) != 4:
            continue
        rel, fn, rnd, val = parts
        try:
            got[(rel, fn, int(rnd))] = float(val)
        except ValueError:
            pass
    print(f"runtime samples: {len(got)}")
    bad, skipped, checked = [], [], 0
    import glob

    for f in sorted(glob.glob("std/**/*.pwe", recursive=True)):
        rel = f[len("std/") :]
        for decl, body in parse_std(f):
            dp = decl_parts(decl)
            if not dp:
                continue
            name, params = dp
            try:
                fn = compile_fn(name, params, body)
            except Exception as ex:  # noqa: BLE001
                skipped.append(f"{rel}:{name}: {ex}")
                continue
            for rnd in (0, 1):
                key = (rel, name, rnd)
                if key not in got:
                    continue
                args = [PROBES[(i + rnd) % len(PROBES)] for i in range(len(params))]
                try:
                    want = fn(*args)
                except Exception as ex:  # noqa: BLE001
                    skipped.append(f"{rel}:{name} r{rnd}: eval {ex}")
                    continue
                have = got[key]
                checked += 1
                if math.isnan(want) and math.isnan(have):
                    continue
                if math.isinf(want) or math.isinf(have):
                    if want == have:
                        continue
                if abs(want - have) > TOL * max(1.0, abs(want), abs(have)):
                    bad.append(f"{rel}:{name} r{rnd} args={args}: pwe={have!r} ref={want!r}")
    print(f"checked={checked} mismatches={len(bad)} skipped={len(skipped)}")
    for b in bad:
        print("MISMATCH", b)
    for s in skipped:
        print("SKIP", s)


main()