//! Temporary exhaustive std sweep (scratch harness, not a permanent test).
use pwe_reference::lang::LangRuntime;
use std::path::Path;

fn std_dir() -> String {
    concat!(env!("CARGO_MANIFEST_DIR"), "/../std").to_string()
}

fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            walk(&p, out);
        } else if p.extension().is_some_and(|x| x == "pwe") {
            out.push(p);
        }
    }
}

/// `(name, arity)` for every `name(params) {` declared inside a `funcs { }` block.
fn funcs_of(src: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let b = src.as_bytes();
    let mut i = 0;
    while let Some(off) = src[i..].find("funcs") {
        let start = i + off;
        let mut j = start + 5;
        while j < b.len() && b[j] != b'{' {
            j += 1;
        }
        if j >= b.len() {
            break;
        }
        let mut depth = 0usize;
        let mut k = j;
        while k < b.len() {
            if b[k] == b'{' {
                depth += 1;
            } else if b[k] == b'}' {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            k += 1;
        }
        let body = &src[j + 1..k];
        for line in body.lines() {
            if !line.starts_with("  ") || line.starts_with("   ") {
                continue;
            }
            let t = line.trim_start();
            if t.starts_with('#') || t.starts_with("//") {
                continue;
            }
            let Some(open) = t.find('(') else { continue };
            let name = t[..open].trim_end();
            if name.is_empty()
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                || name.starts_with(|c: char| c.is_ascii_digit())
            {
                continue;
            }
            let Some(close_rel) = t[open..].find(')') else {
                continue;
            };
            let close = open + close_rel;
            if !t[close + 1..].trim_start().starts_with('{') {
                continue;
            }
            let params = &t[open + 1..close];
            let arity = params.split(',').filter(|p| !p.trim().is_empty()).count();
            out.push((name.to_string(), arity));
        }
        i = k + 1;
    }
    out
}

const PROBES: [f64; 10] = [1.0, 2.0, 0.5, 3.0, 10.0, 1.5, 0.25, 4.0, 100.0, 0.001];

fn args(arity: usize, round: usize) -> String {
    (0..arity)
        .map(|i| format!("{}", PROBES[(i + round) % PROBES.len()]))
        .collect::<Vec<_>>()
        .join(", ")
}

#[test]
fn sweep_all_std_files_compile_and_step() {
    let root = Path::new(&std_dir()).to_path_buf();
    let mut files = Vec::new();
    walk(&root, &mut files);
    files.sort();
    println!("SWEEP files={}", files.len());
    let mut bad = Vec::new();
    for f in &files {
        let rel = f.strip_prefix(&root).unwrap().display().to_string();
        match LangRuntime::compile_file(f) {
            Ok(mut rt) => {
                if let Err(e) = rt.step_cross_n(4) {
                    bad.push(format!("{rel}: step: {e:?}"));
                    continue;
                }
                for (id, ent) in rt.scene.iter() {
                    if let Some(st) = ent.state.as_ref() {
                        for (i, v) in st.values.iter().enumerate() {
                            if !v.is_finite() {
                                bad.push(format!("{rel}: {id:?} slot{i} = {v}"));
                            }
                        }
                    }
                }
            }
            Err(e) => bad.push(format!("{rel}: compile: {e:?}")),
        }
    }
    if !bad.is_empty() {
        panic!("{} failures:\n{}", bad.len(), bad.join("\n"));
    }
}

/// Every declared std function is callable with generic non-zero arguments and
/// does not trap. Prints `module|func|round|value` for every call so an
/// external reference implementation can diff the numbers.
#[test]
fn sweep_every_std_function_call() {
    let root = Path::new(&std_dir()).to_path_buf();
    let mut files = Vec::new();
    walk(&root, &mut files);
    files.sort();
    let mut traps = Vec::new();
    let mut calls = 0usize;
    for f in &files {
        let rel = f.strip_prefix(&root).unwrap().display().to_string();
        let src = std::fs::read_to_string(f).unwrap();
        let funcs = funcs_of(&src);
        if funcs.is_empty() {
            continue;
        }
        let modname = rel
            .trim_end_matches(".pwe")
            .rsplit('/')
            .next()
            .unwrap()
            .to_string();
        let chunks: Vec<&[(String, usize)]> = funcs.chunks(16).collect();
        for round in 0..2 {
            let mut src = String::new();
            src.push_str(&format!("import \"{}\"\n", f.display()));
            src.push_str("world { gravity = (0, 0, 0)\n");
            for (ei, ch) in chunks.iter().enumerate() {
                let slots = ch.iter().map(|_| "0.0").collect::<Vec<_>>().join(", ");
                src.push_str(&format!("  entity e{ei} {{ state = ({slots}) }}\n"));
            }
            src.push_str("}\nsystems {\n");
            for (ei, ch) in chunks.iter().enumerate() {
                src.push_str(&format!("  update {{ on = e{ei}; dt = 1.0\n"));
                for (si, (name, arity)) in ch.iter().enumerate() {
                    src.push_str(&format!(
                        "    s[{si}] = {modname}.{name}({}) + 0.0\n",
                        args(*arity, round)
                    ));
                }
                src.push_str("  }\n");
            }
            src.push_str("}\n");
            let p = std::env::temp_dir().join(format!(
                "pwe_probe_{}_{}.pwe",
                rel.replace('/', "_"),
                round
            ));
            std::fs::write(&p, &src).unwrap();
            calls += funcs.len();
            match LangRuntime::compile_file(&p) {
                Ok(mut rt) => match rt.step_cross_n(1) {
                    Ok(()) => {
                        for (ei, ch) in chunks.iter().enumerate() {
                            let st = rt
                                .scene
                                .get(pwe_api::EntityId(ei as u128 + 1))
                                .and_then(|e| e.state.as_ref());
                            for (si, v) in st
                                .map(|s| s.values.to_vec())
                                .unwrap_or_default()
                                .iter()
                                .enumerate()
                            {
                                if si < ch.len() {
                                    println!("{}|{}|{}|{v:.17e}", rel, ch[si].0, round, v = v);
                                }
                            }
                        }
                    }
                    Err(e) => traps.push(format!("{rel} round{round}: step {e:?}")),
                },
                Err(e) => traps.push(format!("{rel} round{round}: compile {e:?}")),
            }
        }
    }
    println!("PROBE calls={calls} traps={}", traps.len());
    if !traps.is_empty() {
        panic!("TRAPS:\n{}", traps.join("\n"));
    }
}
