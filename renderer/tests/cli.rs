//! The program as the mod runs it: JSON in, JSON out.
//!
//! tests/fixtures/geometry.json holds what the Python backend (v3) drew for
//! every formula of the corpus (bin/corpus at v3.0.0) at cell 19x42 and
//! minShrink 0.7: columns, rows and the text row. The new engine must place
//! formulas on the same cells, give or take one, with the baseline on the
//! same row.
//!
//! The TeX fallback's tests need TeX Live on PATH (latex and dvipng; dvips,
//! Ghostscript and tikz-cd for pictures); without it they print a note and
//! pass. Each run gets a cache folder of its own, so no test sees another's
//! TeX pictures and none reaches ~/.cache.

use std::ffi::OsStr;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// A cache folder no other run shares.
fn fresh_cache() -> std::path::PathBuf {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    std::env::temp_dir().join(format!(
        "typeset-test-cache-{}-{}",
        std::process::id(),
        COUNT.fetch_add(1, Ordering::Relaxed)
    ))
}

fn run(args: &[&str], stdin: &str) -> Value {
    let cache = fresh_cache();
    let answer = run_with_cache(args, stdin, &cache);
    let _ = std::fs::remove_dir_all(&cache);
    answer
}

fn run_with_cache(args: &[&str], stdin: &str, cache: &std::path::Path) -> Value {
    run_with_env(args, stdin, cache, &[])
}

/// As `run_with_cache`, with these variables set as well.
fn run_with_env(args: &[&str], stdin: &str, cache: &std::path::Path, env: &[(&str, &OsStr)]) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_typeset-render"))
        .args(args)
        .env("TMUX", "") // never ask a tmux server the test happens to run under
        .env("XDG_CACHE_HOME", cache)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the program starts");
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "exit status {:?}", out.status);
    serde_json::from_slice(&out.stdout).expect("JSON on stdout")
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// Whether the TeX fallback can run here; prints a note when it cannot.
fn tex_here(test: &str) -> bool {
    let found = on_path("latex") && on_path("dvipng");
    if !found {
        eprintln!("note: {test} skipped, latex or dvipng is not on PATH");
    }
    found
}

/// Whether TeX pictures (tikz-cd, ```tikz blocks) can be drawn here.
fn pictures_here(test: &str) -> bool {
    let found = tex_here(test) && on_path("dvips") && on_path("gs") && on_path("kpsewhich") && {
        let out = Command::new("kpsewhich").arg("tikz-cd.sty").output();
        out.is_ok_and(|o| o.status.success())
    };
    if !found {
        eprintln!("note: {test} skipped, dvips, Ghostscript or tikz-cd is missing");
    }
    found
}

/// Whether kpsewhich finds `file`.
fn tex_has(file: &str) -> bool {
    Command::new("kpsewhich")
        .arg(file)
        .output()
        .is_ok_and(|out| out.status.success())
}

/// How many pixels of a result's picture hold ink (none without a picture).
fn inked(result: &Value) -> usize {
    use base64::Engine;
    let Some(png) = result["png"].as_str() else {
        return 0;
    };
    let bytes = base64::engine::general_purpose::STANDARD.decode(png).unwrap();
    let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
    let mut rgba = vec![0; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut rgba).unwrap();
    assert_eq!(frame.color_type, png::ColorType::Rgba);
    rgba[..frame.buffer_size()]
        .chunks(4)
        .filter(|pixel| pixel[3] > 0)
        .count()
}

fn render(items: Value, options: Value) -> Vec<Value> {
    let answer = run(&[], &json!({ "items": items, "options": options }).to_string());
    answer["results"].as_array().cloned().unwrap()
}

fn options() -> Value {
    json!({ "fg": "#4c4f69", "cell": "19x42", "minShrink": 0.7 })
}

#[test]
fn answers_with_the_cell_and_colour_it_drew_for() {
    let answer = run(
        &[],
        &json!({ "items": [{ "latex": "x", "display": false }], "options": options() }).to_string(),
    );
    assert_eq!(answer["cell"], json!({ "width": 19, "height": 42 }));
    assert_eq!(answer["fg"], "#4c4f69");
    let picture = &answer["results"][0];
    assert_eq!(
        (picture["rows"].as_u64(), picture["textRow"].as_u64()),
        (Some(1), Some(0))
    );
    assert!(picture["columns"].as_u64().unwrap() <= 2);
    assert!(
        picture["png"].as_str().unwrap().starts_with("iVBORw0KGgo"),
        "a base64 PNG"
    );
}

#[test]
fn a_bad_formula_fails_alone() {
    let results = render(
        json!([{ "latex": r"\frac{a}", "display": false }, { "latex": "y", "display": false }]),
        options(),
    );
    assert!(results[0]["error"].is_string());
    assert!(results[1]["png"].is_string());
}

#[test]
fn refuses_empty_and_overlong_formulas() {
    let long = "x".repeat(4001);
    let results = render(
        json!([{ "latex": "  % only a comment", "display": false }, { "latex": long, "display": false }]),
        options(),
    );
    assert_eq!(results[0]["error"], "empty formula");
    assert_eq!(results[1]["error"], "formula longer than 4000 characters");
}

#[test]
fn the_users_macros_are_defined() {
    // \R is built into the engine: the user's definition still wins, and
    // \DeclareMathOperator works though the engine lacks it.
    let macros = "\\newcommand{\\R}{\\mathbb{R}}\n\\newcommand\\Id{I}\n\\DeclareMathOperator{\\tr}{tr}\n\\DeclareMathOperator*{\\argmax}{arg\\,max}";
    let options = json!({ "fg": "#4c4f69", "cell": "19x42", "macros": macros });
    let results = render(
        json!([{ "latex": r"\R^n \Id \tr A \argmax_x f", "display": false }]),
        options.clone(),
    );
    assert!(results[0]["png"].is_string(), "{}", results[0]);
    let health = run(&["--check"], &json!({ "options": options }).to_string());
    assert!(health["problems"].as_array().unwrap().is_empty(), "{health}");
}

#[test]
fn a_definition_ratex_cannot_read_is_left_to_tex() {
    // RaTeX reads no optional argument's default: it would draw the rest
    // of the definition before every formula.
    let macros = "\\newcommand{\\set}[2][x]{\\{#1 : #2\\}}\n\\newenvironment{foo}{}{}\n\\newcommand{\\Id}{J}\\renewcommand{\\Id}{I}";
    let off = json!({ "fg": "#4c4f69", "cell": "19x42", "texFallback": false });
    let mut with = off.clone();
    with["macros"] = json!(macros);
    let items = json!([{ "latex": "y", "display": false }, { "latex": r"\Id + \set{a}", "display": false }]);
    let plain = render(items.clone(), off);
    let results = render(items, with.clone());
    assert_eq!(results[0]["columns"], plain[0]["columns"], "{}", results[0]);
    assert!(results[0]["png"].is_string(), "{}", results[0]);
    let error = results[1]["error"].as_str().unwrap_or_default();
    assert!(
        error.contains(r"\set is defined in the macros option"),
        "{}",
        results[1]
    );
    let health = run(&["--check"], &json!({ "options": with }).to_string());
    let problems = health["problems"].to_string();
    assert!(problems.contains(r"\\newcommand{\\set}[2][x]"), "{health}");
    assert!(problems.contains(r"\\newenvironment{foo}"), "{health}");
    assert!(!problems.contains(r"\\Id"), "{health}");
}

#[test]
fn a_starred_newcommand_is_read() {
    let options = json!({ "fg": "#4c4f69", "cell": "19x42", "texFallback": false, "macros": "\\newcommand*{\\pp}{p}" });
    let results = render(json!([{ "latex": r"\pp + y", "display": false }]), options);
    assert_eq!(results[0]["engine"], "ratex", "{}", results[0]);
}

#[test]
fn cjk_text_with_no_font_for_it_is_not_drawn_blank() {
    // RaTeX would draw the formula without its CJK text.
    let options =
        json!({ "fg": "#4c4f69", "cell": "19x42", "texFallback": false, "cjkFont": "/nonexistent/font.ttc#0" });
    let results = render(
        json!([{ "latex": r"\text{面积} = ab", "display": false }, { "latex": "x", "display": false }]),
        options.clone(),
    );
    assert!(
        results[0]["error"].as_str().unwrap_or_default().contains("no CJK font"),
        "{}",
        results[0]
    );
    assert!(results[1]["png"].is_string(), "{}", results[1]);
    // A file that is no font, or no CJK font, is named as a problem.
    let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    let health = run(&["--check"], &json!({ "options": { "cjkFont": manifest } }).to_string());
    assert!(health["problems"].to_string().contains("cjkFont"), "{health}");
}

#[test]
fn a_runaway_macro_stops() {
    let results = render(
        json!([{ "latex": r"\def\a{\a}\a", "display": false }]),
        json!({ "fg": "#4c4f69", "cell": "19x42", "texFallback": false }),
    );
    assert!(results[0]["error"].is_string());
}

#[test]
fn a_package_formula_falls_back_to_tex() {
    let items = json!([
        { "latex": r"\SI{9.81}{\meter\per\second\squared}", "display": false },
        { "latex": r"\dv{f}{x} + \qty(\frac{a}{b})", "display": true },
        { "latex": "x^2", "display": false },
        // Unicode RaTeX takes, in math and in \text, beside a package command.
        { "latex": "\\SI{3}{\\metre} × α ≤ x² \\text{at 25°C}", "display": false },
    ]);
    let off = render(
        items.clone(),
        json!({ "fg": "#4c4f69", "cell": "19x42", "texFallback": false }),
    );
    assert!(off[0]["error"].as_str().unwrap().contains(r"\SI"), "{}", off[0]);
    if !tex_here("a_package_formula_falls_back_to_tex") {
        return;
    }
    let on = render(items, options());
    assert_eq!(on[0]["engine"], "tex", "{}", on[0]);
    assert_eq!(on[1]["engine"], "tex", "{}", on[1]);
    assert_eq!(on[2]["engine"], "ratex");
    assert_eq!(on[3]["engine"], "tex", "{}", on[3]);
    // On one text row, as the old TeX backend drew it (8 columns, 1 row).
    assert_eq!((on[0]["rows"].as_u64(), on[0]["textRow"].as_u64()), (Some(1), Some(0)));
    assert!((7..=9).contains(&on[0]["columns"].as_u64().unwrap()), "{}", on[0]);
}

/// A format holds every file its preamble loaded, not only the packages it
/// names: when a file a user's package reads changes, the next formula is
/// typeset with the new one, as it would be without a format.
#[test]
fn a_changed_file_a_package_reads_is_seen_through_the_format() {
    if !tex_here("a_changed_file_a_package_reads_is_seen_through_the_format") {
        return;
    }
    let cache = fresh_cache();
    let home = cache.join("texmf");
    let package = home.join("tex/latex/tsdeps");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(package.join("tsdeps.sty"), "\\input{tsdeps-inner.tex}\n").unwrap();
    let inner = package.join("tsdeps-inner.tex");
    let columns = |value: &str| {
        let request = json!({
            "items": [{ "latex": format!(r"\SI{{{value}}}{{\metre}} \tsval"), "display": false }],
            "options": { "fg": "#4c4f69", "cell": "19x42", "packages": ["tsdeps"] },
        });
        let answer = run_with_env(&[], &request.to_string(), &cache, &[("TEXMFHOME", home.as_os_str())]);
        let result = &answer["results"][0];
        assert_eq!(result["engine"], "tex", "{result}");
        result["columns"].as_u64().unwrap()
    };
    std::fs::write(&inner, "\\newcommand\\tsval{1}\n").unwrap();
    // The first request makes the format, the second is drawn from it.
    let narrow = columns("901");
    assert_eq!(columns("902"), narrow);
    let formats = std::fs::read_dir(cache.join("typeset/fmt")).map_or(0, |listing| {
        listing
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "fmt"))
            .count()
    });
    if formats == 0 {
        eprintln!("note: no format was made (no latex.fmt?), its dependency test skipped");
        let _ = std::fs::remove_dir_all(&cache);
        return;
    }
    // Longer, so the change shows in the size whatever the clock.
    std::fs::write(&inner, "\\newcommand\\tsval{1111111111111111111111111111111}\n").unwrap();
    let wide = columns("903");
    assert!(
        wide > narrow + 20,
        "the new definition is used: {narrow} then {wide} columns"
    );
    assert_eq!(columns("904"), wide, "and the format made again");
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn ink_beside_the_box_is_kept() {
    // \mathclap's ink stands out of a box of no width: the old backend drew
    // these 7 and 6 columns wide.
    let results = render(
        json!([
            { "latex": r"\displaystyle\sum_{\mathclap{1\le i\le j\le n}} x_{ij}", "display": false },
            { "latex": r"\mathclap{\sum} \quad \mathllap{x} \mathrlap{y} \quad \clap{z} \llap{w} \rlap{v}", "display": false },
        ]),
        options(),
    );
    assert!(results[0]["columns"].as_u64().unwrap() >= 7, "{}", results[0]);
    assert!(results[1]["columns"].as_u64().unwrap() >= 6, "{}", results[1]);
}

#[test]
fn a_mirrored_box_is_drawn_as_its_content() {
    if !tex_here("a_mirrored_box_is_drawn_as_its_content") {
        return;
    }
    // dvipng cannot mirror, scale or rotate: the content is drawn instead
    // of an empty page or the options as text.
    let results = render(
        json!([
            { "latex": r"\reflectbox{KaTeX}", "display": false },
            { "latex": r"\reflectbox{$x^2$}", "display": false },
            { "latex": r"\ndownarrow \nuparrow", "display": false },
        ]),
        options(),
    );
    assert_eq!(results[0]["engine"], "tex", "{}", results[0]);
    assert!(results[0]["columns"].as_u64().unwrap() >= 5, "{}", results[0]);
    assert!(results[1]["columns"].as_u64().unwrap() >= 2, "{}", results[1]);
    assert!(results[2]["columns"].as_u64().unwrap() <= 6, "{}", results[2]);
}

#[test]
fn tex_cannot_read_files_outside_its_folder() {
    use std::os::unix::fs::OpenOptionsExt;
    if !tex_here("tex_cannot_read_files_outside_its_folder") {
        return;
    }
    if !cfg!(target_os = "linux") {
        eprintln!("note: tex_cannot_read_files_outside_its_folder skipped, nothing limits what TeX reads here");
        return;
    }
    // A file only this user may read, beside the runs' folders in the
    // temporary folder (not /etc/hostname, which NixOS keeps in the store
    // every run reads).
    let secret = fresh_cache().with_extension("txt");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&secret)
        .and_then(|mut file| file.write_all(b"secret"))
        .unwrap();
    let path = secret.display();
    let name = secret.file_name().unwrap().to_string_lossy();
    // Were the file read, its first line and a 200 pt rule would draw: far
    // more than the two columns of a lone x.
    let read =
        format!(r"\newread\r \openin\r={path} \ifeof\r x\else \read\r to\l \text{{\l}}\rule{{200pt}}{{10pt}}\fi");
    let results = render(
        json!([
            { "latex": read, "display": false },
            { "latex": format!(r"\input{{{path}}}"), "display": false },
            { "latex": format!(r"\input{{../{name}}}"), "display": false },
            // pdfTeX opens these itself, not through \openin: a hash or the
            // bytes of a file it can read, 30 columns and more; nothing of
            // one it cannot.
            { "latex": format!(r"\text{{\pdfmdfivesum file{{{path}}}}}"), "display": false },
            { "latex": format!(r"\text{{\pdffiledump length 20{{{path}}}}}"), "display": false },
            { "latex": format!(r"\text{{\pdfmdfivesum file{{../{name}}}}}"), "display": false },
            // The renderer's environment, which a run inherits.
            { "latex": r"\text{\pdfmdfivesum file{/proc/self/environ}}", "display": false },
        ]),
        options(),
    );
    let _ = std::fs::remove_file(&secret);
    for k in [0, 3, 4, 5, 6] {
        assert!(
            results[k]["error"].is_string() || results[k]["columns"].as_u64() <= Some(2),
            "{k}: {}",
            results[k]
        );
    }
    // Refused by the kernel, latex stops with no error in its log: the
    // reason is kpathsea's line on stderr ("latex: <file>: Permission
    // denied"). TeX Live 2025 and older refuse it first, with a "!" line.
    let refused = results[1]["error"].as_str().unwrap_or_default();
    assert!(
        refused.contains(&format!(": {path}: ")) || refused.contains("TeX: !"),
        "{}",
        results[1]
    );
    assert!(results[2]["error"].is_string(), "{}", results[2]);
}

#[test]
fn dvipng_reads_no_image_outside_the_folder() {
    if !tex_here("dvipng_reads_no_image_outside_the_folder") {
        return;
    }
    // dvipng loads a PSfile special's PNG itself, from any path: RaTeX
    // refuses \special, so this goes to TeX.
    let image = fresh_cache().with_extension("png");
    std::fs::write(&image, b"\x89PNG\r\n\x1a\n").unwrap();
    let latex = format!(
        r#"x\special{{PSfile="{}" llx=0 lly=0 urx=72 ury=36 rwi=720}}"#,
        image.display()
    );
    let results = render(json!([{ "latex": latex, "display": true }]), options());
    let _ = std::fs::remove_file(&image);
    assert!(results[0]["png"].is_null(), "{}", results[0]);
    assert!(
        results[0]["error"].as_str().unwrap().contains("PSfile"),
        "{}",
        results[0]
    );
}

#[test]
#[cfg(target_os = "linux")]
fn tex_cannot_read_a_pipe_the_renderer_was_given() {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    if !tex_here("tex_cannot_read_a_pipe_the_renderer_was_given") {
        return;
    }
    // A pipe that holds "secret", its writing end closed, open in the
    // renderer as descriptor 9 (and in nothing else this test starts):
    // as a pipe of Claude Code's would be, were it not closed at exec.
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"secret").unwrap();
    drop(writer);
    let fd = reader.as_raw_fd();
    let cache = fresh_cache();
    let leak = r"\newread\zz\errmessage{READ[\pdfmdfivesum file{/proc/self/fd/9}]}";
    let request = json!({ "items": [{ "latex": leak, "display": false }], "options": options() });
    let mut command = Command::new(env!("CARGO_BIN_EXE_typeset-render"));
    command
        .env("TMUX", "")
        .env("XDG_CACHE_HOME", &cache)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: dup2 or fcntl alone, between fork and exec. dup2 leaves a
    // descriptor that is 9 already as it is, close-on-exec.
    unsafe {
        command.pre_exec(move || {
            let done = if fd == 9 {
                libc::fcntl(9, libc::F_SETFD, 0)
            } else {
                libc::dup2(fd, 9)
            };
            if done < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop(reader);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&cache);
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    let error = answer["results"][0]["error"].as_str().unwrap_or_default();
    // The MD5 of "secret", were it read.
    assert!(!error.contains("5EBE2294ECD0E0F08EAB7690D2A6EE69"), "{error}");
    assert!(error.contains("READ[]"), "{error}");
}

#[test]
fn a_package_linked_into_texmfhome_loads_and_opens_nothing_beside_it() {
    if !tex_here("a_package_linked_into_texmfhome_loads_and_opens_nothing_beside_it") {
        return;
    }
    // As a dotfiles folder does: the package in TEXMFHOME is a link to a
    // file elsewhere in the home folder, beside the user's other files.
    let home = fresh_cache();
    let (tree, dotfiles) = (home.join("texmf/tex/latex/zzfoo"), home.join("dotfiles"));
    for dir in [&tree, &dotfiles] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(
        dotfiles.join("zzfoo.sty"),
        "\\ProvidesPackage{zzfoo}\n\\newcommand\\zzfoo{Z}\n",
    )
    .unwrap();
    std::fs::write(dotfiles.join("notes.txt"), "secret").unwrap();
    std::os::unix::fs::symlink("../../../../dotfiles/zzfoo.sty", tree.join("zzfoo.sty")).unwrap();
    let notes = dotfiles.join("notes.txt");
    let leak = format!(
        r"\newread\zz\errmessage{{READ[\pdffiledump length 6{{{}}}]}}",
        notes.display()
    );
    let request = |items: Value| {
        json!({ "items": items, "options": { "fg": "#4c4f69", "cell": "19x42", "packages": ["zzfoo"] } }).to_string()
    };
    let texmf = home.join("texmf");
    let env = [("HOME", home.as_os_str()), ("TEXMFHOME", texmf.as_os_str())];
    let cache = home.join("cache");
    let health = run_with_env(&["--check"], &request(json!([])), &cache, &env);
    let items = json!([
        { "latex": r"\zzfoo", "display": false },
        { "latex": r"\SI{3}{m}", "display": false },
        { "latex": leak, "display": false },
    ]);
    let results = run_with_env(&[], &request(items), &cache, &env)["results"].clone();
    let _ = std::fs::remove_dir_all(&home);
    assert_eq!(health["tex"]["works"], true, "{health}");
    assert_eq!(results[0]["engine"], "tex", "{}", results[0]);
    assert_eq!(results[1]["engine"], "tex", "{}", results[1]);
    // "secret" in hexadecimal, were it read (as it is where nothing limits
    // what TeX reads).
    let error = results[2]["error"].as_str().unwrap_or_default();
    if cfg!(target_os = "linux") {
        assert!(error.contains("READ[]"), "{}", results[2]);
    }
}

#[test]
fn a_package_of_several_files_loads_however_it_is_linked() {
    if !tex_here("a_package_of_several_files_loads_however_it_is_linked") {
        return;
    }
    // Packages whose .sty inputs a file of their own beside it: zzbar's
    // folder linked into TEXMFHOME whole (as GNU stow does), zzbaz's files
    // linked one by one, zzqux's one file linked alone into a folder that
    // also holds a link to a private file, and zzhome in a TEXMFHOME at
    // the home folder.
    let home = fresh_cache();
    let (latex, dotfiles) = (home.join("texmf/tex/latex"), home.join("dotfiles"));
    let package = |folder: &std::path::Path, name: &str| {
        std::fs::create_dir_all(folder).unwrap();
        let sty = format!("\\ProvidesPackage{{{name}}}\n\\input{{{name}-defs.tex}}\n");
        std::fs::write(folder.join(format!("{name}.sty")), sty).unwrap();
        std::fs::write(
            folder.join(format!("{name}-defs.tex")),
            format!("\\newcommand\\{name}{{Y}}\n"),
        )
        .unwrap();
    };
    package(&dotfiles.join("zzbar"), "zzbar");
    package(&dotfiles.join("zzbaz"), "zzbaz");
    package(&home.join("tex/latex/zzhome"), "zzhome");
    std::fs::create_dir_all(latex.join("zzbaz")).unwrap();
    std::fs::write(
        dotfiles.join("zzqux.sty"),
        "\\ProvidesPackage{zzqux}\n\\newcommand\\zzqux{Q}\n",
    )
    .unwrap();
    std::fs::write(dotfiles.join("notes.txt"), "secret").unwrap();
    std::fs::write(home.join("private.txt"), "secret").unwrap();
    let link = |target: &str, name: &str| std::os::unix::fs::symlink(target, latex.join(name)).unwrap();
    link("../../../dotfiles/zzbar", "zzbar");
    link("../../../../dotfiles/zzbaz/zzbaz.sty", "zzbaz/zzbaz.sty");
    link("../../../../dotfiles/zzbaz/zzbaz-defs.tex", "zzbaz/zzbaz-defs.tex");
    link("../../../dotfiles/zzqux.sty", "zzqux.sty");
    link("../../../private.txt", "private.tex");
    // "secret" in hexadecimal, were a file read.
    let read = |file: &str| {
        let leak = format!(r"\newread\zz\errmessage{{READ[\pdffiledump length 6{{{file}}}]}}");
        json!({ "latex": leak, "display": false })
    };
    let request = |items: Value, packages: Value| {
        json!({ "items": items, "options": { "fg": "#4c4f69", "cell": "19x42", "packages": packages } }).to_string()
    };
    let cache = home.join("cache");
    let texmf = home.join("texmf");
    let linked = [("HOME", home.as_os_str()), ("TEXMFHOME", texmf.as_os_str())];
    let packages = json!(["zzbar", "zzbaz", "zzqux"]);
    let health = run_with_env(&["--check"], &request(json!([]), packages.clone()), &cache, &linked);
    let items = json!([
        { "latex": r"\zzbar", "display": false },
        { "latex": r"\zzbaz", "display": false },
        { "latex": r"\zzqux", "display": false },
        { "latex": r"\SI{3}{m}", "display": false },
        read(&dotfiles.join("notes.txt").to_string_lossy()),
        read("private.tex"),
        read(&home.join("private.txt").to_string_lossy()),
    ]);
    let results = run_with_env(&[], &request(items, packages), &cache, &linked)["results"].clone();
    let at_home = [("HOME", home.as_os_str()), ("TEXMFHOME", home.as_os_str())];
    // Beside zzhome's folder, in a tree the run is not given.
    let beside = home.join("tex/latex/notes.txt");
    std::fs::write(&beside, "secret").unwrap();
    let items = json!([
        { "latex": r"\zzhome", "display": false },
        read(&beside.to_string_lossy()),
    ]);
    let in_home = run_with_env(&[], &request(items, json!(["zzhome"])), &cache, &at_home)["results"].clone();
    let _ = std::fs::remove_dir_all(&home);
    assert_eq!(health["tex"]["works"], true, "{health}");
    for result in [&results[0], &results[1], &results[2], &results[3], &in_home[0]] {
        assert_eq!(result["engine"], "tex", "{result}");
    }
    if cfg!(target_os = "linux") {
        for result in [&results[4], &results[5], &results[6], &in_home[1]] {
            let error = result["error"].as_str().unwrap_or_default();
            assert!(error.contains("READ[]"), "{result}");
        }
    }
}

#[test]
fn a_font_with_only_a_metafont_source_is_drawn() {
    if !pictures_here("a_font_with_only_a_metafont_source_is_drawn") {
        return;
    }
    if !on_path("mktexpk") || !on_path("mf") || !tex_has("bbm.sty") {
        eprintln!("note: a_font_with_only_a_metafont_source_is_drawn skipped, mktexpk, mf or bbm is missing");
        return;
    }
    // Empty font caches: no bitmap of bbm made before, so dvipng and dvips
    // have mktexpk make each, where a run may write.
    let root = fresh_cache();
    let (var, fonts) = (root.join("var"), root.join("fonts"));
    for dir in [&var, &fonts] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let request = json!({
        "items": [
            // dvipng; at a size no other test asks for.
            { "latex": r"\text{\font\x=bbm10 at 14.1pt \x 1R}", "display": false },
            // dvips and Ghostscript.
            { "latex": r"\begin{tikzcd} \mathbbm{1} \arrow[r] & B \end{tikzcd}", "display": true },
        ],
        "options": { "fg": "#4c4f69", "cell": "19x42", "packages": ["bbm"] },
    })
    .to_string();
    let env = [("TEXMFVAR", var.as_os_str()), ("VARTEXFONTS", fonts.as_os_str())];
    let made = run_with_env(&[], &request, &root.join("cache"), &env)["results"].clone();
    // With no bitmap to be had (mktexnam fails), the picture is not drawn
    // blank, nor in another font.
    let none = [("MT_MKTEXNAM", OsStr::new("/bin/false")), env[0], env[1]];
    let unmade = run_with_env(&[], &request, &root.join("cache-unmade"), &none)["results"].clone();
    let written: Vec<_> = std::fs::read_dir(&fonts).unwrap().flatten().map(|e| e.path()).collect();
    let _ = std::fs::remove_dir_all(&root);
    assert!(inked(&made[0]) > 50, "{}", made[0]);
    assert_eq!(made[1]["engine"], "tex", "{}", made[1]);
    for k in [0, 1] {
        assert!(
            unmade[k]["error"].as_str().unwrap_or_default().contains("bbm10"),
            "{k}: {}",
            unmade[k]
        );
    }
    assert!(written.is_empty(), "fonts made outside the run's folder: {written:?}");
}

#[test]
fn tex_in_an_endless_loop_is_stopped_by_the_time_limit() {
    if !tex_here("tex_in_an_endless_loop_is_stopped_by_the_time_limit") {
        return;
    }
    let started = Instant::now();
    let cache = fresh_cache();
    let request = json!({
        "items": [
            { "latex": r"\def\a{\a}\a", "display": false },
            { "latex": r"\nosuchcommand", "display": false },
        ],
        "options": options(),
    });
    let results = run_with_cache(&[], &request.to_string(), &cache)["results"].clone();
    let kept = std::fs::read_dir(cache.join("typeset").join("tex")).map_or(0, |dir| dir.count());
    let _ = std::fs::remove_dir_all(&cache);
    let error = results[0]["error"].as_str().unwrap();
    assert!(error.contains("TeX took longer than"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(15), "{:?}", started.elapsed());
    // TeX's own error is kept on disk; the time limit, which a busy machine
    // may hit too, is not.
    assert!(
        results[1]["error"].as_str().unwrap().contains("TeX: !"),
        "{}",
        results[1]
    );
    assert_eq!(kept, 1);
}

#[test]
fn a_tikz_cd_diagram_draws_through_tex() {
    if !pictures_here("a_tikz_cd_diagram_draws_through_tex") {
        return;
    }
    let diagram = r#"\begin{tikzcd} A \arrow[r, "f"] \arrow[d] & B \arrow[d] \\ C \arrow[r] & D \end{tikzcd}"#;
    let results = render(json!([{ "latex": diagram, "display": true }]), options());
    assert_eq!(results[0]["engine"], "tex", "{}", results[0]);
    assert!(results[0]["rows"].as_u64().unwrap() >= 3, "{}", results[0]);
    let off = render(
        json!([{ "latex": diagram, "display": true }]),
        json!({ "fg": "#4c4f69", "cell": "19x42", "texFallback": false }),
    );
    assert!(off[0]["error"].as_str().unwrap().contains("texFallback"), "{}", off[0]);
}

#[test]
fn a_ghostscript_that_fails_says_why_in_the_error_and_in_check() {
    if !pictures_here("a_ghostscript_that_fails_says_why_in_the_error_and_in_check") {
        return;
    }
    // A gs first on PATH that stops as ld.so does when it may not load a
    // library: a formula never reaches it, a diagram does.
    let folder = fresh_cache();
    let bin = folder.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let why = "gs: error while loading shared libraries: libgs.so: cannot open shared object file";
    let gs = bin.join("gs");
    std::fs::write(&gs, format!("#!/bin/sh\necho '{why}' >&2\nexit 127\n")).unwrap();
    std::fs::set_permissions(&gs, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin.clone()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let env = [("PATH", path.as_os_str())];
    let cache = folder.join("cache");
    let request = |items: Value| json!({ "items": items, "options": options() }).to_string();
    let health = run_with_env(&["--check"], &request(json!([])), &cache, &env);
    let diagram = json!([{ "latex": r"\begin{tikzcd} A \arrow[r] & B \end{tikzcd}", "display": true }]);
    let results = run_with_env(&[], &request(diagram), &cache, &env)["results"].clone();
    let _ = std::fs::remove_dir_all(&folder);
    assert_eq!(health["tex"]["works"], true, "{health}");
    let problems = health["problems"].to_string();
    assert!(
        problems.contains(&format!("tikz-cd test failed: Ghostscript exited 127: {why}")),
        "{health}"
    );
    let error = results[0]["error"].as_str().unwrap_or_default();
    assert_eq!(error, format!("Ghostscript exited 127: {why}"), "{}", results[0]);
}

#[test]
fn a_tikz_block_draws_as_a_picture_that_fits() {
    if !pictures_here("a_tikz_block_draws_as_a_picture_that_fits") {
        return;
    }
    let picture = "\\usetikzlibrary{arrows.meta}\n\\draw[-{Stealth}] (0,0) -- (12,3) node[right] {$x^2$};\n\\draw (0,0) circle (1);";
    let tall = "\\draw (0,0) -- (0,40);";
    let results = render(
        json!([
            { "latex": picture, "kind": "tikz" },
            { "latex": tall, "kind": "tikz" },
            { "latex": "\\usepackage{shellesc}\n\\draw (0,0) -- (1,1);", "kind": "tikz" },
        ]),
        json!({ "fg": "#4c4f69", "cell": "19x42", "maxColumns": 40 }),
    );
    assert_eq!(results[0]["engine"], "tex", "{}", results[0]);
    assert!(results[0]["columns"].as_u64().unwrap() <= 40, "{}", results[0]);
    assert!(results[0]["png"].as_str().unwrap().starts_with("iVBORw0KGgo"));
    assert_eq!(results[1]["rows"].as_u64(), Some(80), "{}", results[1]);
    assert!(
        results[2]["error"].as_str().unwrap().contains("shellesc"),
        "{}",
        results[2]
    );
}

#[test]
fn display_formulas_are_drawn_whole() {
    // minShrink lets an inline fraction shrink into one row; a display one keeps its size.
    let results = render(
        json!([{ "latex": r"\frac{a}{b}", "display": false }, { "latex": r"\frac{a}{b}", "display": true }]),
        options(),
    );
    assert!(results[0]["rows"].as_u64() <= results[1]["rows"].as_u64());
    assert!(results[1]["rows"].as_u64().unwrap() >= 2);
}

#[test]
fn a_narrow_space_shrinks_a_long_formula() {
    let latex = r"a_1 + a_2 + a_3 + a_4 + a_5 + a_6 + a_7 + a_8 + a_9 + a_{10}";
    let wide = render(json!([{ "latex": latex, "display": false }]), options());
    let narrow = render(
        json!([{ "latex": latex, "display": false }]),
        json!({ "fg": "#4c4f69", "cell": "19x42", "maxColumns": 12 }),
    );
    assert!(wide[0]["columns"].as_u64().unwrap() > 12);
    assert!(narrow[0]["columns"].as_u64().unwrap() <= 12, "{}", narrow[0]);
}

#[test]
fn check_reports_a_working_engine() {
    let health = run(&["--check"], &json!({ "options": options() }).to_string());
    assert_eq!(health["ok"], true, "{health}");
    assert_eq!(health["engine"], "ratex");
    assert_eq!(health["texFallback"], true);
    assert_eq!(health["tex"]["latex"], on_path("latex"));
    assert_eq!(health["tex"]["gs"], on_path("gs"));
    assert!(health["problems"].as_array().unwrap().is_empty(), "{health}");
    if tex_here("check_reports_a_working_engine") {
        assert_eq!(health["tex"]["works"], true, "{health}");
    }
}

#[test]
fn detect_names_a_cell_and_a_colour() {
    let found = run(&["--detect"], "");
    assert!(found["cell"]["width"].as_u64().unwrap() >= 2);
    assert!(found["fg"].as_str().unwrap().starts_with('#'));
}

#[test]
fn places_the_corpus_on_the_cells_the_old_backend_did() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/geometry.json")).unwrap();
    let items = fixture["items"].as_array().unwrap();
    let request: Vec<Value> = items
        .iter()
        .map(|it| json!({ "latex": it["latex"], "display": it["display"] }))
        .collect();
    let results = render(Value::Array(request), options());
    let (mut compared, mut close, mut same_row, mut by_tex) = (0, 0, 0, 0);
    let mut far = Vec::new();
    let mut missing = Vec::new();
    for (old, new) in items.iter().zip(&results) {
        if new["engine"] == "tex" {
            by_tex += 1;
        }
        if old["corpus"] == "claude" && old.get("error").is_none() && new.get("error").is_some() {
            missing.push(old["latex"].as_str().unwrap().to_string());
        }
        if old.get("error").is_some() || new.get("error").is_some() {
            continue;
        }
        compared += 1;
        let d = |k: &str| (new[k].as_i64().unwrap() - old[k].as_i64().unwrap()).abs();
        if d("columns") <= 1 && d("rows") <= 1 {
            close += 1;
        } else {
            far.push(old["latex"].as_str().unwrap().chars().take(50).collect::<String>());
        }
        if d("textRow") == 0 {
            same_row += 1;
        }
    }
    let close_share = f64::from(close) / f64::from(compared);
    let row_share = f64::from(same_row) / f64::from(compared);
    eprintln!(
        "{compared} compared, {close} within one cell, {same_row} on the same text row; {by_tex} drawn by the TeX fallback"
    );
    if tex_here("the TeX part of the corpus test") {
        assert!(
            missing.is_empty(),
            "Claude's formulas the old backend drew: {missing:?}"
        );
        assert!(by_tex >= 6, "only {by_tex} drawn by TeX");
    }
    assert!(compared > 1400, "only {compared} formulas drawn by both");
    assert!(close_share >= 0.97, "{close_share:.3} within one cell; far: {far:?}");
    assert!(row_share >= 0.99, "{row_share:.3} on the same text row");
}

/// A ```mermaid block's source, from tests/fixtures/mermaid.
fn mermaid(name: &str) -> String {
    let path = format!("{}/tests/fixtures/mermaid/{name}.mmd", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(path).unwrap()
}

fn diagram(source: &str, max_columns: u32) -> Value {
    let results = render(
        json!([{ "latex": source, "kind": "diagram" }]),
        json!({ "maxColumns": max_columns }),
    );
    results[0].clone()
}

fn drawn_lines(answer: &Value) -> Vec<String> {
    let lines = answer["lines"]
        .as_array()
        .unwrap_or_else(|| panic!("no drawing: {answer}"));
    lines.iter().map(|line| line.as_str().unwrap().to_string()).collect()
}

/// The text of every `id["label"]` in a flowchart.
fn flowchart_labels(source: &str) -> Vec<String> {
    let label = regex::Regex::new(r#"\["([^"]*)"\]"#).unwrap();
    label.captures_iter(source).map(|c| c[1].to_string()).collect()
}

#[test]
fn tree_flowcharts_draw_as_the_mindmaps_they_are() {
    // Claude's own diagrams, written both ways: about 40 nodes, Chinese labels.
    for (tree, mind, size) in [
        ("tree-short", "mindmap-short", (60, 38)),
        ("tree-long", "mindmap-long", (67, 39)),
    ] {
        let flow = diagram(&mermaid(tree), 255);
        let lines = drawn_lines(&flow);
        assert_eq!(lines, drawn_lines(&diagram(&mermaid(mind), 255)), "{tree} and {mind}");
        assert_eq!((flow["columns"].as_u64().unwrap(), lines.len() as u64), size, "{tree}");
        // Every label as written, each on a line of its own.
        for label in flowchart_labels(&mermaid(tree)) {
            assert!(
                lines
                    .iter()
                    .any(|line| line.ends_with(&format!("── {label}")) || line == &format!("│ {label} │")),
                "{tree}: {label} not drawn as written"
            );
        }
    }
}

#[test]
fn a_flowchart_that_is_not_a_tree_is_left_to_the_hooks() {
    let results = render(
        json!([
            { "latex": "graph TD\n  A --> C\n  B --> C", "kind": "diagram" },
            { "latex": "flowchart LR\n  A -->|yes| B", "kind": "diagram" },
            { "latex": "x", "display": false },
        ]),
        options(),
    );
    assert_eq!(results[0]["error"], "not a tree: C has two parents");
    assert_eq!(results[1]["error"], "not a tree: an edge has a label");
    assert!(results[2]["png"].is_string(), "a formula in the same batch draws");
}

#[test]
fn a_diagram_keeps_to_max_columns() {
    let source = mermaid("tree-long");
    let narrow = diagram(&source, 40);
    let lines = drawn_lines(&narrow);
    assert!(narrow["columns"].as_u64().unwrap() <= 40);
    assert!(lines.iter().any(|line| line.ends_with('…')), "long labels cut");
    assert_eq!(diagram(&source, 16)["error"], "tree is 67 columns wide, 16 available");
}
