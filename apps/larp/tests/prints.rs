use std::fs;
use std::path::{Path, PathBuf};

/// Explicit allowlist of source directories enforced by the broken-pipe-safe
/// printing lint. `crates/larp-shader/` and `apps/larp-launcher/` are excluded
/// BEFORE directory traversal to preserve `Cache: NONE` boundaries and keep
/// launcher diagnostics independent.
const ALLOWLISTED_DIRS: &[&str] = &[
    "apps/larp/src",
    "crates/larp-loader/src",
    "crates/larp-hle/src",
];

const EXCLUDED_DIRS: &[&str] = &["crates/larp-shader", "apps/larp-launcher"];

fn normalize_rel_str(s: &str) -> String {
    let replaced = s.replace('\\', "/");
    replaced
        .trim_start_matches("./")
        .trim_matches('/')
        .to_owned()
}

fn normalize_rel_path(path: &Path) -> String {
    normalize_rel_str(&path.to_string_lossy())
}

fn is_excluded_rel(rel_norm: &str, excluded: &[&str]) -> bool {
    let rel_low = rel_norm.to_ascii_lowercase();
    excluded.iter().any(|ex| {
        let ex_low = normalize_rel_str(ex).to_ascii_lowercase();
        rel_low == ex_low || rel_low.starts_with(&format!("{ex_low}/"))
    })
}

fn find_direct_prints_in_source(path: &Path, src: &str) -> Vec<String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut violations = Vec::new();

    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        // Line comment `// ...`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */` (supports nesting)
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw string literal `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`
        let raw_start = if b == b'r' {
            Some(i + 1)
        } else if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'r' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_start {
            let prev_ident = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if !prev_ident {
                let mut hashes = 0usize;
                while j < len && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < len && bytes[j] == b'"' {
                    i = j + 1;
                    while i < len {
                        if bytes[i] == b'\n' {
                            line += 1;
                            i += 1;
                            continue;
                        }
                        if bytes[i] == b'"' {
                            let mut k = i + 1;
                            let mut matched = 0usize;
                            while matched < hashes && k < len && bytes[k] == b'#' {
                                matched += 1;
                                k += 1;
                            }
                            if matched == hashes {
                                i = k;
                                break;
                            }
                        }
                        i += 1;
                    }
                    continue;
                }
            }
        }
        // Standard string literal `"..."`
        if b == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    if i + 1 < len && bytes[i + 1] == b'\n' {
                        line += 1;
                    }
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == b'\n' {
                    line += 1;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Character literal `'x'`, `'🔥'`, or `'\''`/`'\n'` (distinguished from lifetime `'a`)
        if b == b'\'' {
            if i + 3 < len && bytes[i + 1] == b'\\' {
                let mut k = i + 3;
                while k < len && bytes[k] != b'\'' && bytes[k] != b'\n' {
                    k += 1;
                }
                if k < len && bytes[k] == b'\'' {
                    i = k + 1;
                    continue;
                }
            } else if let Some(ch) = src[i + 1..].chars().next() {
                let close = i + 1 + ch.len_utf8();
                if ch != '\'' && ch != '\n' && close < len && bytes[close] == b'\'' {
                    i = close + 1;
                    continue;
                }
            }
            i += 1;
            continue;
        }

        // Identifier + `!`
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &src[start..i];
            if matches!(ident, "println" | "eprintln" | "print" | "eprint") {
                let mut ws = i;
                while ws < len && bytes[ws].is_ascii_whitespace() {
                    ws += 1;
                }
                if ws < len && bytes[ws] == b'!' {
                    // Allow `larp_core::out::println!` / `out::println!` (and `macro_rules!` def).
                    let prefix = src[..start].trim_end();
                    let allowed = prefix.ends_with("out::")
                        || prefix.ends_with("macro_rules!")
                        || prefix.ends_with("fn");
                    if !allowed {
                        violations.push(format!("{}:{}: direct `{ident}!`", path.display(), line));
                    }
                }
            }
            continue;
        }

        i += 1;
    }

    violations
}

fn walk_dir(
    root: &Path,
    dir: &Path,
    excluded: &[&str],
    on_enter_dir: &mut impl FnMut(&Path),
    violations: &mut Vec<String>,
) {
    let rel = dir.strip_prefix(root).unwrap_or(dir);
    let rel_norm = normalize_rel_path(rel);
    if is_excluded_rel(&rel_norm, excluded) {
        return;
    }
    on_enter_dir(dir);
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for child in children {
        let child_rel = child.strip_prefix(root).unwrap_or(&child);
        let child_norm = normalize_rel_path(child_rel);
        if is_excluded_rel(&child_norm, excluded) {
            continue;
        }
        if child.is_dir() {
            walk_dir(root, &child, excluded, on_enter_dir, violations);
        } else if child.extension().and_then(|e| e.to_str()) == Some("rs")
            && let Ok(src) = fs::read_to_string(&child)
        {
            violations.extend(find_direct_prints_in_source(&child, &src));
        }
    }
}

fn scan_allowlisted_dirs(
    root: &Path,
    allowlisted: &[&str],
    excluded: &[&str],
    mut on_enter_dir: impl FnMut(&Path),
) -> Vec<String> {
    let mut violations = Vec::new();
    for raw_rel in allowlisted {
        let rel_norm = normalize_rel_str(raw_rel);
        // Check exclusion BEFORE constructing or traversing the target directory.
        if is_excluded_rel(&rel_norm, excluded) {
            continue;
        }
        let target = root.join(&rel_norm);
        if target.is_dir() {
            walk_dir(root, &target, excluded, &mut on_enter_dir, &mut violations);
        }
    }
    violations
}

#[test]
fn no_direct_std_prints_in_allowlisted_crates() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root from apps/larp");
    let mut visited = Vec::new();
    let violations = scan_allowlisted_dirs(workspace_root, ALLOWLISTED_DIRS, EXCLUDED_DIRS, |d| {
        visited.push(d.to_path_buf());
    });
    assert!(!visited.is_empty(), "allowlisted directories must be scanned");
    for dir in &visited {
        let norm = normalize_rel_path(dir.strip_prefix(workspace_root).unwrap_or(dir));
        assert!(
            !is_excluded_rel(&norm, EXCLUDED_DIRS),
            "excluded directory was traversed: {norm}"
        );
    }
    assert!(
        violations.is_empty(),
        "found direct std print macros (use larp_core::out::* instead):\n{}",
        violations.join("\n")
    );
}

#[test]
fn excluded_larp_shader_subtree_is_never_traversed_even_on_windows_paths() {
    let base = std::env::temp_dir().join(format!(
        "larp-prints-lint-fixture-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&base);

    let larp_src = base.join("apps").join("larp").join("src");
    let shader_src = base.join("crates").join("larp-shader").join("src");
    let shader_sub = shader_src.join("emit").join("by_hash");
    let launcher_src = base
        .join("apps")
        .join("larp-launcher")
        .join("src-tauri")
        .join("src");
    fs::create_dir_all(&larp_src).unwrap();
    fs::create_dir_all(&shader_sub).unwrap();
    fs::create_dir_all(&launcher_src).unwrap();

    fs::write(
        larp_src.join("ok.rs"),
        r##"
fn ok() {
    larp_core::out::println!("safe {}", 1);
    // println!("commented out");
    let _s = "eprintln!(\"in string\")";
    let _r = r#"print!("in raw string")"#;
}
"##,
    )
    .unwrap();
    fs::write(
        larp_src.join("bad.rs"),
        "fn bad() { println!(\"boom\"); }\n",
    )
    .unwrap();
    fs::write(
        shader_src.join("untouched.rs"),
        "fn shader_debug() { println!(\"must never be traversed\"); }\n",
    )
    .unwrap();
    fs::write(
        shader_sub.join("nested.rs"),
        "fn nested_shader() { eprintln!(\"must never be traversed\"); }\n",
    )
    .unwrap();
    fs::write(
        launcher_src.join("ui.rs"),
        "fn launcher_log() { eprintln!(\"launcher excluded\"); }\n",
    )
    .unwrap();

    // Intentionally pass BOTH Windows `\` paths and excluded subtrees to prove
    // exclusion happens BEFORE entering/traversing `crates/larp-shader/` or `apps/larp-launcher/`.
    let mixed_inputs = [
        r"apps\larp\src",
        r"crates\larp-shader",
        r"crates\larp-shader\src",
        "crates/larp-shader/src/emit",
        r"apps\larp-launcher\src-tauri\src",
    ];
    let mut visited = Vec::new();
    let violations = scan_allowlisted_dirs(&base, &mixed_inputs, EXCLUDED_DIRS, |d| {
        visited.push(normalize_rel_path(d.strip_prefix(&base).unwrap_or(d)));
    });

    assert!(
        visited.iter().any(|d| d == "apps/larp/src"),
        "expected apps/larp/src to be visited: {visited:?}"
    );
    for dir in &visited {
        assert!(
            !dir.contains("larp-shader"),
            "crates/larp-shader subtree must NEVER be traversed: {visited:?}"
        );
        assert!(
            !dir.contains("larp-launcher"),
            "apps/larp-launcher subtree must NEVER be traversed: {visited:?}"
        );
    }
    assert_eq!(violations.len(), 1, "unexpected violations: {violations:?}");
    assert!(violations[0].contains("bad.rs"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn warm_protocol_golden_lines_match_byte_for_byte() {
    let golden = [
        "WARM_STAGE shaders 120/450 (cached=100 translated=18 failed=2)",
        "WARM_STAGE pipelines 500/1200 (cached=350 compiled=145 failed=5)",
        "WARM_DONE shaders=450/450 pipelines=1200/1200 elapsed_ms=9876 manifest_flushed=1",
        "WARM_DONE shaders=450/450 pipelines=1/2 elapsed_ms=9876 manifest_flushed=0 incomplete=1",
        "No shader catalog found yet — run the game once to record shaders.",
    ];
    let mut actual = Vec::new();
    for line in golden {
        larp_core::out::writeln_safe(&mut actual, format_args!("{line}"));
    }
    let expected = format!("{}\n", golden.join("\n"));
    assert_eq!(actual, expected.as_bytes());
}

#[test]
fn mixed_case_windows_exclusions_and_escaped_char_literals_are_handled() {
    assert!(is_excluded_rel(
        &normalize_rel_str(r"Crates\Larp-Shader\src\emit.rs"),
        EXCLUDED_DIRS
    ));
    assert!(is_excluded_rel(
        &normalize_rel_str(r"APPS\LARP-LAUNCHER\src\main.rs"),
        EXCLUDED_DIRS
    ));
    assert!(!is_excluded_rel(
        &normalize_rel_str(r"Apps\Larp\src\main.rs"),
        EXCLUDED_DIRS
    ));

    let src = r#"
fn demo<'a>(x: &'a str) {
    let _u = '🔥';
    let a = '\''; println!("caught"); let b = '\'';
    let c = '\\'; eprintln!("caught");
    let _ = (x, a, b, c);
}
"#;
    let violations = find_direct_prints_in_source(Path::new("demo.rs"), src);
    assert_eq!(
        violations.len(),
        2,
        "expected both println! and eprintln! to be caught: {violations:?}"
    );
    assert!(violations[0].contains("println!"));
    assert!(violations[1].contains("eprintln!"));
}
