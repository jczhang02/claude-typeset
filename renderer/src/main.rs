//! typeset-render: renders the LaTeX in Claude Code replies to PNG pictures
//! that fill whole terminal cells, and mermaid trees to lines of text. The
//! mod runs it once per batch.
//!
//!     typeset-render            JSON request on stdin, JSON answer on stdout
//!     typeset-render --check    JSON health (an optional {"options": {...}} on stdin)
//!     typeset-render --detect   JSON {"cell", "fg"} the 'auto' options resolve to now
//!     typeset-render --version
//!
//! See protocol.rs for the request and the answer.

mod cache;
mod detect;
mod diagram;
mod fit;
mod fonts;
mod normalize;
mod protocol;
mod ratex;
mod sandbox;
mod tex;

use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};

use serde_json::{Value, json};

use protocol::{Answer, ItemResult, Kind, MAX_LATEX, MAX_TIKZ, Options};

pub const VERSION: &str = concat!("typeset-render ", env!("CARGO_PKG_VERSION"));

fn read_stdin() -> Value {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() || input.trim().is_empty() {
        return Value::Null;
    }
    serde_json::from_str(&input).unwrap_or(Value::Null)
}

/// One formula through RaTeX: its picture, or (Err) why RaTeX could not
/// typeset it, which the TeX fallback may still. A panic in the engine
/// fails this formula alone.
fn ratex_item(
    latex: &str,
    display: bool,
    cfg: &Options,
    macros: &str,
    fg: [f32; 3],
    cell: protocol::Cell,
) -> Result<ItemResult, String> {
    if let Some(c) = fonts::missing(latex) {
        return Err(format!("no CJK font found that has {c} (see the cjkFont option)"));
    }
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        ratex::typeset(latex, display, fg, cfg.pt_px, macros)
    }));
    match outcome {
        Ok(Ok(ink)) => Ok(fit::fit(&ink, display, cfg, cell).by("ratex")),
        Ok(Err(error)) => Err(error),
        Err(_) => Err("renderer failed on this formula".into()),
    }
}

/// What becomes of one item: a result now, or a job for TeX.
enum Plan {
    Done(ItemResult),
    Tex(tex::Job),
}

/// With "deferTex", a formula's TeX job becomes a deferral the hooks send
/// again in a call of its own, unless its answer is ready without TeX (a
/// picture on disk). A ```tikz block and an item sent back for TeX keep
/// their job.
fn defer(plan: Plan, item: &protocol::Item, tex: &tex::Tex) -> Plan {
    let Plan::Tex(job) = plan else {
        return plan;
    };
    if item.to_tex || matches!(job, tex::Job::Tikz { .. }) {
        return Plan::Tex(job);
    }
    Plan::Done(tex.ready(&job).unwrap_or_else(|| match &job {
        tex::Job::Formula { ratex_error, .. } => ItemResult::deferred(ratex_error.clone()),
        _ => ItemResult::deferred(""),
    }))
}

fn plan_item(
    item: &protocol::Item,
    cfg: &Options,
    macros: &str,
    fg: [f32; 3],
    cell: protocol::Cell,
    tex: &tex::Tex,
) -> Plan {
    if item.kind == Kind::Diagram {
        return Plan::Done(match diagram::draw(&item.latex, cfg.max_columns as usize) {
            Ok(drawing) => ItemResult::Drawing {
                lines: drawing.lines,
                columns: drawing.columns as u32,
            },
            Err(error) => ItemResult::failure(error),
        });
    }
    if item.kind == Kind::Tikz {
        if item.latex.chars().count() > MAX_TIKZ {
            return Plan::Done(ItemResult::failure(format!(
                "tikz block longer than {MAX_TIKZ} characters"
            )));
        }
        return Plan::Tex(tex::Job::Tikz {
            source: item.latex.clone(),
        });
    }
    if item.latex.chars().count() > MAX_LATEX {
        return Plan::Done(ItemResult::failure(format!(
            "formula longer than {MAX_LATEX} characters"
        )));
    }
    let latex = normalize::normalize(&item.latex, item.display);
    if latex.trim().is_empty() {
        return Plan::Done(ItemResult::failure("empty formula"));
    }
    if tex::is_diagram(&latex) {
        // RaTeX cannot draw tikz-cd: straight to TeX.
        return Plan::Tex(tex::Job::Diagram {
            latex,
            display: item.display,
        });
    }
    if item.to_tex && tex.falls_back() {
        // RaTeX refused it in the call that deferred it.
        return Plan::Tex(tex::Job::Formula {
            latex,
            display: item.display,
            ratex_error: item.ratex_error.clone(),
        });
    }
    match ratex_item(&latex, item.display, cfg, macros, fg, cell) {
        Ok(result) => Plan::Done(result),
        Err(error) if tex.falls_back() => Plan::Tex(tex::Job::Formula {
            latex,
            display: item.display,
            ratex_error: error,
        }),
        Err(error) => Plan::Done(ItemResult::failure(error)),
    }
}

fn render(request: &Value) -> Value {
    if !request.is_object() {
        return json!({ "error": "bad request: not a JSON object", "results": [] });
    }
    let mut cfg = protocol::parse_options(request.get("options").unwrap_or(&Value::Null));
    let items = protocol::parse_items(request);
    let cell = detect::detect_cell(&cfg.cell);
    cfg.fit_to_cell(cell);
    let fg = detect::detect_fg(&cfg.fg);
    // A diagram is text: only pictures need the CJK font.
    let pictured = |item: &&protocol::Item| item.kind != Kind::Diagram;
    if items.iter().filter(pictured).any(|item| fonts::needs_cjk(&item.latex)) || fonts::needs_cjk(&cfg.macros) {
        fonts::install(&cfg.cjk_font);
    }
    let tex = tex::Tex::new(&cfg, cell, &fg);
    let results = answer(&items, &cfg, cell, &fg, &tex);

    serde_json::to_value(Answer { cell, fg, results }).unwrap_or(Value::Null)
}

/// The results of `items`, in order, drawn in colour `fg`.
fn answer(items: &[protocol::Item], cfg: &Options, cell: protocol::Cell, fg: &str, tex: &tex::Tex) -> Vec<ItemResult> {
    let (macros, _) = ratex::user_macros(&cfg.macros);
    let colour = detect::rgb(fg);
    let plans: Vec<Plan> = items
        .iter()
        .map(|item| {
            let plan = plan_item(item, cfg, &macros, colour, cell, tex);
            if cfg.defer_tex { defer(plan, item, tex) } else { plan }
        })
        .collect();
    let jobs: Vec<tex::Job> = plans
        .iter()
        .filter_map(|plan| match plan {
            Plan::Tex(job) => Some(job.clone()),
            Plan::Done(_) => None,
        })
        .collect();
    let mut typeset = tex.run_all(&jobs).into_iter();
    plans
        .into_iter()
        .map(|plan| match plan {
            Plan::Done(result) => result,
            Plan::Tex(_) => typeset
                .next()
                .unwrap_or_else(|| ItemResult::failure("renderer failed on this formula")),
        })
        .collect()
}

/// One formula through RaTeX alone, for the checks.
fn probe(latex: &str, cfg: &Options, macros: &str, fg: [f32; 3], cell: protocol::Cell) -> ItemResult {
    ratex_item(&normalize::normalize(latex, false), false, cfg, macros, fg, cell).unwrap_or_else(ItemResult::failure)
}

fn check(request: &Value) -> Value {
    let mut cfg = protocol::parse_options(request.get("options").unwrap_or(&Value::Null));
    let cell = detect::detect_cell(&cfg.cell);
    cfg.fit_to_cell(cell);
    let fg = detect::detect_fg(&cfg.fg);
    let font = fonts::install(&cfg.cjk_font);
    let mut problems: Vec<String> = Vec::new();
    if !cfg.cjk_font.is_empty() && font.as_deref() != Some(cfg.cjk_font.as_str()) {
        problems.push(format!("cjkFont {} is not a font file with CJK glyphs", cfg.cjk_font));
    }
    let test = probe(r"\frac{a}{b}", &cfg, "", detect::rgb(&fg), cell);
    let ok = matches!(test, ItemResult::Picture { .. });
    if let ItemResult::Failure { error } = &test {
        problems.push(format!("test formula failed: {error}"));
    }
    if ok && !cfg.macros.is_empty() {
        let (macros, refused) = ratex::user_macros(&cfg.macros);
        problems.extend(refused.iter().map(|why| format!("macros: {why}")));
        if let ItemResult::Failure { error } = probe("x", &cfg, &macros, detect::rgb(&fg), cell) {
            problems.push(format!("macros: {error}"));
        }
    }
    // TeX's problems are notes: formulas draw without it.
    let (tex, notes) = tex::health(&cfg, cell, &fg);
    problems.extend(notes);
    json!({
        "ok": ok,
        "version": VERSION,
        "engine": "ratex",
        "texFallback": cfg.tex_fallback,
        "tex": tex,
        "cjkFont": font,
        "cell": cell,
        "fg": fg,
        "problems": problems,
    })
}

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_default();
    let answer = match mode.as_str() {
        "" => render(&read_stdin()),
        "--check" => check(&read_stdin()),
        "--detect" => {
            let cell = detect::detect_cell("auto");
            json!({ "cell": cell, "fg": detect::detect_fg("auto") })
        }
        "--version" => {
            println!("{VERSION}");
            return;
        }
        other => {
            eprintln!("typeset-render: unknown argument {other}");
            std::process::exit(2);
        }
    };
    println!("{answer}");
}

#[cfg(test)]
mod tests {
    use super::*;

    const CELL: protocol::Cell = protocol::Cell { width: 10, height: 22 };

    /// A fresh folder for a test's pictures, never the user's cache.
    fn picture_folder(name: &str) -> std::path::PathBuf {
        let folder = std::env::temp_dir().join(format!("typeset-defer-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn results(request: Value, folder: &std::path::Path) -> Vec<ItemResult> {
        let cfg = protocol::parse_options(request.get("options").unwrap_or(&Value::Null));
        let items = protocol::parse_items(&request);
        let tex = tex::Tex::new(&cfg, CELL, "#000000").keeping_in(Some(folder.to_path_buf()));
        answer(&items, &cfg, CELL, "#000000", &tex)
    }

    fn engine(result: &ItemResult) -> &str {
        match result {
            ItemResult::Picture { engine, .. } => engine,
            _ => "",
        }
    }

    /// With deferTex a batch answers its RaTeX formula and defers the ones
    /// TeX must typeset (or refuses one at once that TeX cannot); sent back
    /// with "engine": "tex" they are typeset by TeX, and a deferring call
    /// then finds the picture on disk and answers it at once. Without
    /// deferTex nothing is deferred.
    #[test]
    fn a_mixed_batch_answers_ratex_and_defers_tex() {
        let marker = serde_json::to_value(ItemResult::deferred("why")).unwrap();
        assert_eq!(marker, json!({ "deferred": true, "ratexError": "why" }));
        assert_eq!(
            serde_json::to_value(ItemResult::deferred("")).unwrap(),
            json!({ "deferred": true })
        );
        let folder = picture_folder("mixed");
        let si = format!(r"\SI{{{}.25}}{{\metre}}", std::process::id());
        let cd = r"\begin{tikzcd} A \arrow[r] & B_{deferred} \end{tikzcd}";
        let items = json!([
            { "latex": r"\frac{a}{b}", "display": false },
            { "latex": si, "display": false },
            { "latex": cd, "display": true },
        ]);
        let options = json!({ "fg": "#000000", "cell": "10x22", "deferTex": true });
        let deferring = results(json!({ "items": items, "options": options }), &folder);
        assert_eq!(engine(&deferring[0]), "ratex", "{deferring:?}");

        let tools = tex::Tools::find();
        // Without Landlock, TeX is off on Linux.
        let falls_back = tools.latex && tools.dvipng && tools.isolated;
        match &deferring[1] {
            ItemResult::Deferred { deferred, ratex_error } => {
                assert!(falls_back && *deferred && !ratex_error.is_empty(), "{deferring:?}");
            }
            ItemResult::Failure { .. } => assert!(!falls_back, "{deferring:?}"),
            other => panic!("not deferred: {other:?}"),
        }
        let draws_diagrams = tools.latex && tools.dvips && tools.gs && tools.isolated;
        match &deferring[2] {
            ItemResult::Deferred { ratex_error, .. } => assert!(draws_diagrams && ratex_error.is_empty()),
            ItemResult::Failure { error } => assert!(
                !draws_diagrams && (error.contains("not found") || error.contains("Landlock")),
                "{error}"
            ),
            other => panic!("not deferred: {other:?}"),
        }

        let plain = json!({ "fg": "#000000", "cell": "10x22" });
        let ratex_alone = results(json!({ "items": [items[0].clone()], "options": plain }), &folder);
        assert_eq!(engine(&ratex_alone[0]), "ratex");
        let ItemResult::Deferred { ratex_error, .. } = &deferring[1] else {
            eprintln!("note: no latex, dvipng or Landlock here, the TeX half skipped");
            std::fs::remove_dir_all(&folder).unwrap();
            return;
        };
        let sent_back = json!([
            { "latex": si, "display": false, "engine": "tex", "ratexError": ratex_error },
            { "latex": r"\nosuchcommand", "display": false, "engine": "tex", "ratexError": "RaTeX said no" },
            { "latex": "x", "display": false, "engine": "tex" },
        ]);
        let typeset = results(json!({ "items": sent_back, "options": options }), &folder);
        assert_eq!(engine(&typeset[0]), "tex", "{typeset:?}");
        match &typeset[1] {
            ItemResult::Failure { error } => assert!(error.starts_with("RaTeX said no; TeX: !"), "{error}"),
            other => panic!("not refused: {other:?}"),
        }
        // Sent back, even a formula RaTeX draws goes to TeX.
        assert_eq!(engine(&typeset[2]), "tex", "{typeset:?}");

        let again = results(json!({ "items": items, "options": options }), &folder);
        assert_eq!(
            format!("{:?}", again[1]),
            format!("{:?}", typeset[0]),
            "on disk: answered at once"
        );
        let whole = results(json!({ "items": [items[1].clone()], "options": plain }), &folder);
        assert_eq!(engine(&whole[0]), "tex", "{whole:?}");
        assert!(!whole.iter().any(|r| matches!(r, ItemResult::Deferred { .. })));
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
