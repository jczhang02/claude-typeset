//! The TeX fallback: a formula RaTeX cannot typeset (a package command such
//! as siunitx's \SI or physics' \dv) is typeset by TeX Live instead, when
//! `latex` and `dvipng` are on PATH and the texFallback option is on. TeX
//! also draws what RaTeX never can: tikz-cd diagrams in a formula and
//! ```tikz blocks, both through dvips and Ghostscript, since dvipng
//! misplaces TikZ's text.
//!
//! Each formula runs alone (fallback is rare), isolated by sandbox.rs, and
//! its picture is kept on disk (cache.rs) before it is fitted to the
//! terminal: a new cell size or reply width fits it again, without TeX.
//! The preamble of a formula or a tikz-cd diagram is loaded from a format
//! file, made once by latex -ini and kept on disk too, as Org mode's LaTeX
//! preview does: it saves two thirds of a latex run. The raster follows
//! RaTeX's scale (dpi = ptPx * 72.27 * SUPERSAMPLE), so fit.rs places a TeX
//! formula with the same arithmetic, its baseline on the text baseline,
//! and scales it down as it does RaTeX's.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cache;
use crate::fit::{self, Ink, MAX_PIXELS, SUPERSAMPLE};
use crate::protocol::{Cell, ItemResult, Options};
use crate::sandbox::{self, Outcome, Reads, Workdir};

/// One formula's latex run; a run that takes longer is the formula's fault.
const FORMULA_TIMEOUT: Duration = Duration::from_secs(6);
/// A TikZ picture's latex run (pgfplots computes its plots in TeX).
const PICTURE_TIMEOUT: Duration = Duration::from_secs(20);
/// \reflectbox and kin, drawn by dvipng as their content (a text box, as
/// graphicx takes it): it cannot draw
/// the PostScript specials graphicx makes of them (the old backend's
/// RENAME did the same).
const MIRRORLESS: &str = r"\AtBeginDocument{\DeclareDocumentCommand\reflectbox{m}{\mbox{#1}}\DeclareDocumentCommand\mathreflectbox{m}{#1}\DeclareDocumentCommand\scalebox{m o m}{\mbox{#3}}\DeclareDocumentCommand\rotatebox{O{} m m}{\mbox{#3}}\DeclareDocumentCommand\resizebox{s m m m}{\mbox{#4}}}";

/// dvipng, dvips, gs, kpsewhich.
const TOOL_TIMEOUT: Duration = Duration::from_secs(10);
/// All TeX runs of one request; later items fail with a passing "timeout".
const REQUEST_BUDGET: Duration = Duration::from_secs(30);
const PARALLEL: usize = 4;
/// Part of every cache key: raise it when the preamble or the way a
/// picture is made or kept changes, so no picture of the old one is reused
/// (6: runs are kept to their files, so no picture of a file a formula
/// read before is shown again; 5 was taken by a build without that limit;
/// 7: a font with only a Metafont source was drawn blank by builds of 6;
/// 8: the picture is kept before it is fitted to the terminal).
const REVISION: u32 = 8;
/// Why TeX is off where nothing keeps its runs from reading any file.
const UNISOLATED: &str = "this kernel has no Landlock (Linux 5.13 or later, turned on), \
                          which keeps a TeX run from reading files outside its folder";
const LOG_READ: u64 = 4 * 1024 * 1024;
/// Format files kept on disk: one per preamble (packages, macros) a user
/// has had lately, a few MB each; the least recently used go first.
const MAX_FORMATS: usize = 8;
const STALE_TMP: Duration = Duration::from_secs(3600);
/// A ```tikz block is at most this many rows tall.
pub const TIKZ_ROWS: u32 = 80;

// Space kept around each formula's box, as ink outside the box is cut off at
// the page edge: 1pt holds an italic overhang. A formula built to put ink
// outside its box (\mathclap, \rlap, a CD arrow's side label...) gets
// OVERHANG_BORDER_PT. fit.rs crops the transparent margin away; dvipng's
// depth counts the border, so the baseline stays where it is.
const BORDER_PT: f64 = 1.0;
const OVERHANG_BORDER_PT: f64 = 60.0;
const PICTURE_BORDER_PT: f64 = 4.0; // TikZ's bounding box leaves out half a line width
pub static OVERHANG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\\(?:math[clr]lap|[clr]lap|smash|begin\s*\{CD\}|makebox)(?:[^A-Za-z]|$)|\\(?:hspace\*?|kern|mkern|hskip|mskip)\s*\{?\s*-").unwrap()
});
static DIAGRAM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\begin\s*\{tikzcd\}").unwrap());

/// Packages of the preamble, in this order, each when installed (preview,
/// amsmath and amssymb are needed). Then the user's `packages`, preview,
/// the user's `macros` and compat.tex. Keep within TeX's 16 math families.
const PACKAGES: &[(&str, &str)] = &[
    // [T1,OT1]: the T1 glyphs (\th, \dh...) are there, OT1 stays the default.
    ("fontenc", "[T1,OT1]"),
    ("lmodern", ""),
    ("amsmath", ""),
    ("amssymb", ""),
    ("mathtools", ""),
    ("mathrsfs", ""),
    ("cancel", ""),
    ("xcolor", ""),
    ("bm", ""),
    ("CJKutf8", ""),
    ("mhchem", "[version=4]"),
    ("siunitx", ""),
    ("dsfont", ""),
    ("stmaryrd", ""),
    ("amscd", ""),
    ("ulem", "[normalem]"),
    ("centernot", ""),
];
const REQUIRED: &[&str] = &["preview", "amsmath", "amssymb"];
// stmaryrd turns the kernel's binary \bigtriangleup/\bigtriangledown into
// big operators; KaTeX and LaTeX keep them binary, so they come back after it.
const STMARYRD_BEFORE: &str = r"\let\tsbigtriangleup\bigtriangleup\let\tsbigtriangledown\bigtriangledown";
const STMARYRD_AFTER: &str = r"\let\bigtriangleup\tsbigtriangleup\let\bigtriangledown\tsbigtriangledown";
/// Packages a ```tikz block may load besides the user's `packages` (tikz
/// and xcolor are loaded anyway).
const TIKZ_PACKAGES: &[&str] = &["pgfplots", "circuitikz", "tikz-3dplot", "tikz", "xcolor"];
const CJK_FONTS: &[&str] = &["gbsn", "bsmi", "ipxm", "mj"];
const COMPAT: &str = include_str!("compat.tex");

// CSS colour names (KaTeX takes them in \color) that xcolor lacks; xcolor's
// own names keep xcolor's values.
const CSS_COLOURS: &str = "aliceblue f0f8ff antiquewhite faebd7 aqua 00ffff aquamarine 7fffd4 azure f0ffff \
beige f5f5dc bisque ffe4c4 black 000000 blanchedalmond ffebcd blue 0000ff blueviolet 8a2be2 brown a52a2a \
burlywood deb887 cadetblue 5f9ea0 chartreuse 7fff00 chocolate d2691e coral ff7f50 cornflowerblue 6495ed \
cornsilk fff8dc crimson dc143c cyan 00ffff darkblue 00008b darkcyan 008b8b darkgoldenrod b8860b \
darkgray a9a9a9 darkgreen 006400 darkgrey a9a9a9 darkkhaki bdb76b darkmagenta 8b008b \
darkolivegreen 556b2f darkorange ff8c00 darkorchid 9932cc darkred 8b0000 darksalmon e9967a \
darkseagreen 8fbc8f darkslateblue 483d8b darkslategray 2f4f4f darkslategrey 2f4f4f darkturquoise 00ced1 \
darkviolet 9400d3 deeppink ff1493 deepskyblue 00bfff dimgray 696969 dimgrey 696969 dodgerblue 1e90ff \
firebrick b22222 floralwhite fffaf0 forestgreen 228b22 fuchsia ff00ff gainsboro dcdcdc ghostwhite f8f8ff \
gold ffd700 goldenrod daa520 gray 808080 green 008000 greenyellow adff2f grey 808080 honeydew f0fff0 \
hotpink ff69b4 indianred cd5c5c indigo 4b0082 ivory fffff0 khaki f0e68c lavender e6e6fa \
lavenderblush fff0f5 lawngreen 7cfc00 lemonchiffon fffacd lightblue add8e6 lightcoral f08080 \
lightcyan e0ffff lightgoldenrodyellow fafad2 lightgray d3d3d3 lightgreen 90ee90 lightgrey d3d3d3 \
lightpink ffb6c1 lightsalmon ffa07a lightseagreen 20b2aa lightskyblue 87cefa lightslategray 778899 \
lightslategrey 778899 lightsteelblue b0c4de lightyellow ffffe0 lime 00ff00 limegreen 32cd32 linen faf0e6 \
magenta ff00ff maroon 800000 mediumaquamarine 66cdaa mediumblue 0000cd mediumorchid ba55d3 \
mediumpurple 9370db mediumseagreen 3cb371 mediumslateblue 7b68ee mediumspringgreen 00fa9a \
mediumturquoise 48d1cc mediumvioletred c71585 midnightblue 191970 mintcream f5fffa mistyrose ffe4e1 \
moccasin ffe4b5 navajowhite ffdead navy 000080 oldlace fdf5e6 olive 808000 olivedrab 6b8e23 orange ffa500 \
orangered ff4500 orchid da70d6 palegoldenrod eee8aa palegreen 98fb98 paleturquoise afeeee \
palevioletred db7093 papayawhip ffefd5 peachpuff ffdab9 peru cd853f pink ffc0cb plum dda0dd \
powderblue b0e0e6 purple 800080 rebeccapurple 663399 red ff0000 rosybrown bc8f8f royalblue 4169e1 \
saddlebrown 8b4513 salmon fa8072 sandybrown f4a460 seagreen 2e8b57 seashell fff5ee sienna a0522d \
silver c0c0c0 skyblue 87ceeb slateblue 6a5acd slategray 708090 slategrey 708090 snow fffafa \
springgreen 00ff7f steelblue 4682b4 tan d2b48c teal 008080 thistle d8bfd8 tomato ff6347 turquoise 40e0d0 \
violet ee82ee wheat f5deb3 white ffffff whitesmoke f5f5f5 yellow ffff00 yellowgreen 9acd32";

// Unicode a model writes in a formula (α, ≤, →, ², ℝ), as TeX math, in
// pairs: RaTeX takes it, so a formula that falls back for another reason
// has it too. Ported from the old backend's UNICODE_MATH; declared for the
// input encoding in \ensuremath, so it works in \text too.
const UNICODE_MATH: &str = r"α \alpha β \beta γ \gamma δ \delta ε \varepsilon ϵ \epsilon ζ \zeta η \eta θ \theta ϑ \vartheta
ι \iota κ \kappa λ \lambda μ \mu µ \mu ν \nu ξ \xi ο o π \pi ϖ \varpi ρ \rho ϱ \varrho σ \sigma
ς \varsigma τ \tau υ \upsilon φ \varphi ϕ \phi χ \chi ψ \psi ω \omega Α A Β B Γ \Gamma Δ \Delta Ε E
Ζ Z Η H Θ \Theta Ι I Κ K Λ \Lambda Μ M Ν N Ξ \Xi Ο O Π \Pi Ρ P Σ \Sigma Τ T Υ \Upsilon Φ \Phi Χ X
Ψ \Psi Ω \Omega − - – - ± \pm ∓ \mp × \times ÷ \div · \cdot ⋅ \cdot ∙ \cdot ∘ \circ … \ldots
⋯ \cdots ⋮ \vdots ⋱ \ddots ∗ * ⋆ \star ≤ \le ≥ \ge ⩽ \leqslant ⩾ \geqslant ≠ \ne ≈ \approx ≡ \equiv
∼ \sim ≃ \simeq ≅ \cong ∝ \propto ≪ \ll ≫ \gg ≔ \coloneqq ≜ \triangleq → \to ← \leftarrow
↔ \leftrightarrow ⇒ \Rightarrow ⇐ \Leftarrow ⇔ \Leftrightarrow ↦ \mapsto ⟶ \longrightarrow
⟹ \Longrightarrow ⟺ \Longleftrightarrow ↑ \uparrow ↓ \downarrow ∈ \in ∉ \notin ∋ \ni ⊂ \subset
⊆ \subseteq ⊃ \supset ⊇ \supseteq ⊊ \subsetneq ∪ \cup ∩ \cap ∖ \setminus ∅ \emptyset ∀ \forall
∃ \exists ∄ \nexists ¬ \neg ∧ \wedge ∨ \vee ⊕ \oplus ⊗ \otimes ⊥ \perp ∥ \parallel ‖ \| ∠ \angle
∑ \sum ∏ \prod ∐ \coprod ∫ \int ∬ \iint ∭ \iiint ∮ \oint ∂ \partial ∇ \nabla √ \surd ∞ \infty
ℓ \ell ℏ \hbar ħ \hbar ℵ \aleph ℘ \wp ℜ \Re ℑ \Im ⟨ \langle ⟩ \rangle ⌊ \lfloor ⌋ \rfloor ⌈ \lceil
⌉ \rceil ℝ \mathbb{R} ℕ \mathbb{N} ℤ \mathbb{Z} ℚ \mathbb{Q} ℂ \mathbb{C} ℙ \mathbb{P} 𝔼 \mathbb{E}
′ ' ″ '' ° {}^\circ † \dagger ‡ \ddagger □ \square ∎ \blacksquare ⁰ ^{0} ¹ ^{1} ² ^{2} ³ ^{3}
⁴ ^{4} ⁵ ^{5} ⁶ ^{6} ⁷ ^{7} ⁸ ^{8} ⁹ ^{9} ⁺ ^{+} ⁻ ^{-} ⁼ ^{=} ⁽ ^{(} ⁾ ^{)} ⁿ ^{n} ⁱ ^{i} ₀ _{0}
₁ _{1} ₂ _{2} ₃ _{3} ₄ _{4} ₅ _{5} ₆ _{6} ₇ _{7} ₈ _{8} ₉ _{9} ₊ _{+} ₋ _{-} ₌ _{=} ₍ _{(} ₎ _{)}
ₐ _{a} ₑ _{e} ₒ _{o} ₓ _{x} ᵢ _{i} ⱼ _{j} ₖ _{k} ₙ _{n}";

/// The TeX programs found on PATH.
#[derive(Debug, Clone, Copy)]
pub struct Tools {
    pub latex: bool,
    pub dvipng: bool,
    pub dvips: bool,
    pub gs: bool,
    /// Whether a run can be kept to its files (see sandbox::isolates):
    /// without it TeX is off.
    pub isolated: bool,
}

impl Tools {
    pub fn find() -> Tools {
        Tools {
            latex: sandbox::on_path("latex"),
            dvipng: sandbox::on_path("dvipng"),
            dvips: sandbox::on_path("dvips"),
            gs: sandbox::on_path("gs"),
            isolated: sandbox::isolates(),
        }
    }

    /// What a picture through dvips and Ghostscript still lacks, as words.
    fn missing_for_pictures(self) -> Vec<&'static str> {
        [("latex", self.latex), ("dvips", self.dvips), ("gs", self.gs)]
            .iter()
            .filter(|(_, found)| !found)
            .map(|(name, _)| *name)
            .collect()
    }
}

/// Whether a formula is a tikz-cd diagram, which only TeX draws.
pub fn is_diagram(latex: &str) -> bool {
    DIAGRAM.is_match(latex)
}

/// What this TeX installation has of the files the preamble may load,
/// and where its trees are.
struct Installed {
    /// The names of those found (siunitx.sty, c70gbsn.fd...).
    names: HashSet<String>,
    /// What a TeX run may read besides its folder and the system's
    /// programs: the TeX trees and the texmf.cnf files kpathsea reads,
    /// and the files found.
    reads: Vec<PathBuf>,
    /// The TeX a format is built with: the path, size and time of each file
    /// found, LaTeX's own format latex.fmt among them, and of the latex
    /// program. None without latex.fmt (then no format is made).
    build: Option<Value>,
}

/// Which of the files the preamble may load this TeX installation has,
/// and where its trees are: one kpsewhich call per process (a process
/// serves one request, so one set of user packages), made only when TeX
/// is needed.
fn installed(user_packages: &[String]) -> &'static Installed {
    static FOUND: OnceLock<Installed> = OnceLock::new();
    FOUND.get_or_init(|| {
        let mut files: Vec<String> = PACKAGES
            .iter()
            .map(|(name, _)| format!("{name}.sty"))
            .chain(["preview.sty", "tikz.sty", "tikz-cd.sty"].map(String::from))
            .chain(CJK_FONTS.iter().map(|font| format!("c70{font}.fd")))
            .chain(user_packages.iter().map(|name| format!("{name}.sty")))
            .collect();
        files.dedup();
        let users: HashSet<String> = user_packages.iter().map(|name| format!("{name}.sty")).collect();
        // Asked for in the same call, latex.fmt costs no process.
        files.push("latex.fmt".into());
        let (found, reads) = kpsewhich(&files, &users);
        let name = |path: &PathBuf| path.file_name().map(|name| name.to_string_lossy().into_owned());
        let names = found
            .iter()
            .filter_map(name)
            .filter(|name| name != "latex.fmt")
            .collect();
        let build = found
            .iter()
            .any(|path| name(path).as_deref() == Some("latex.fmt"))
            .then(|| {
                let program = sandbox::which("latex").and_then(|path| path.canonicalize().ok());
                found
                    .iter()
                    .chain(program.as_ref())
                    .filter_map(|path| stamp(path))
                    .collect()
            });
        Installed { names, reads, build }
    })
}

/// Between the folders of texmf.cnf and the TeX trees in what kpsewhich
/// expands: no path, as each of those is absolute.
const TREES_MARK: &str = "typeset-trees";

/// The paths of those of `files` kpsewhich finds (it exits 1 when any one
/// is missing, so its answer is read whatever the exit status), and what a
/// TeX run reads (see `tex_reads`), asked in the same call; for those in
/// `users` (the user's packages), the files beside them too (see
/// `beside`). kpsewhich itself reads anything: it is given no text from a
/// reply.
fn kpsewhich(files: &[String], users: &HashSet<String>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let Ok(dir) = Workdir::new() else {
        return (Vec::new(), Vec::new());
    };
    // Printed first, on one line, joined by colons. TEXMF holds the
    // system's and the user's trees, the formats among them; VARTEXFONTS
    // holds fonts made before.
    let expand = format!("-expand-braces=$TEXMFCNF:{TREES_MARK}:$TEXMF:$TEXMFSYSVAR:$TEXMFVAR:$VARTEXFONTS");
    let mut argv = vec!["kpsewhich", "-engine=pdftex", &expand];
    argv.extend(files.iter().map(String::as_str));
    sandbox::run(&argv, &dir.path, TOOL_TIMEOUT, Some("out"), Reads::Anything);
    let out = sandbox::read_text(&dir.file("out"), 1 << 20).unwrap_or_default();
    let mut lines = out.lines().map(str::trim).filter(|line| !line.is_empty()).peekable();
    let mut reads = lines
        .next_if(|line| line.contains(TREES_MARK))
        .map(tex_reads)
        .unwrap_or_default();
    let found: Vec<PathBuf> = lines.map(PathBuf::from).collect();
    // Each file found is given as well, where it really is: a package
    // linked into TEXMFHOME from elsewhere (a dotfiles folder) is read
    // there, outside every tree, as is one in a tree sandbox.rs leaves
    // out (TEXMFHOME at the home folder).
    reads.extend(found.iter().filter_map(|file| file.canonicalize().ok()));
    let theirs = found.iter().filter(|file| {
        file.file_name()
            .is_some_and(|name| users.contains(&*name.to_string_lossy()))
    });
    reads.extend(theirs.flat_map(|file| beside(file)));
    reads.sort();
    reads.dedup();
    (found, reads)
}

/// What a user's package `file` (where kpsewhich found it) may load
/// beside it, as a .sty that inputs a .def or .cfg of its own does: the
/// folder it was found in, where that really is (a package folder linked
/// into TEXMFHOME, as GNU stow makes it, or one in a TEXMFHOME at the home
/// folder, which the trees leave out), and each link in that folder to a
/// file beside the package's own (its files linked one by one). Not the
/// folder a link to the package leads to: a package linked alone from a
/// dotfiles folder would open all of that folder. Nor a link in its
/// folder that leads anywhere else (a private file linked in beside it).
fn beside(file: &Path) -> Vec<PathBuf> {
    let (Some(Ok(folder)), Ok(real)) = (file.parent().map(Path::canonicalize), file.canonicalize()) else {
        return Vec::new();
    };
    let links: Vec<PathBuf> = std::fs::read_dir(&folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_symlink()))
        .filter_map(|entry| entry.path().canonicalize().ok())
        .filter(|target| target.is_file() && target.parent() == real.parent())
        .collect();
    std::iter::once(folder).chain(links).collect()
}

/// What a TeX run may read, from kpsewhich's expansion of
/// `$TEXMFCNF:typeset-trees:<trees>`: the texmf.cnf in each folder of
/// TEXMFCNF (which lists /, /usr and /usr/bin, so never those folders
/// whole), and each tree that exists. sandbox.rs leaves out any that holds
/// the home or temporary folder.
fn tex_reads(expanded: &str) -> Vec<PathBuf> {
    let (cnf, trees) = expanded.split_once(TREES_MARK).unwrap_or_default();
    // An entry may start with !! (search ls-R only) and hold // or ..
    // (//var/lib/texmf); one that does not exist is left out.
    let found = |entry: &str| {
        let path = Path::new(entry.trim_start_matches("!!"));
        path.is_absolute().then(|| path.canonicalize().ok()).flatten()
    };
    let configs = cnf.split(':').filter_map(found).map(|folder| folder.join("texmf.cnf"));
    let mut reads: Vec<PathBuf> = configs
        .filter(|file| file.is_file())
        .chain(trees.split(':').filter_map(found))
        .collect();
    reads.sort();
    reads.dedup();
    reads
}

/// A file's path, size and time: they change when the file is replaced.
fn stamp(path: &Path) -> Option<Value> {
    let meta = std::fs::metadata(path).ok()?;
    let time = meta.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    Some(json!([path.to_string_lossy(), meta.len(), time.as_nanos().to_string()]))
}

pub fn has_package(user_packages: &[String], name: &str) -> bool {
    installed(user_packages).names.contains(&format!("{name}.sty"))
}

/// The first TeX "!" line, with the undefined name when there is one.
fn first_error(log: &str) -> Option<String> {
    static FOLLOW: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:l\.\d+|<[a-z ]+>) .*?(\\[A-Za-z]+|\\.)\s*$").unwrap());
    let lines: Vec<&str> = log.lines().collect();
    for (k, line) in lines.iter().enumerate() {
        if !line.starts_with('!') {
            continue;
        }
        if line.contains("Undefined control sequence") {
            for follow in lines.iter().skip(k + 1).take(5) {
                if let Some(found) = FOLLOW.captures(follow) {
                    return Some(format!("{line} {}", &found[1]));
                }
            }
        }
        return Some(line.chars().take(300).collect());
    }
    None
}

/// The box a run measured: (width, height, depth) in TeX points.
fn measured(log: &str) -> Option<(f64, f64, f64)> {
    static DIM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^TSDIM (-?[\d.]+)pt,(-?[\d.]+)pt,(-?[\d.]+)pt$").unwrap());
    // The last: a formula may \typeout a line that looks like it, but
    // only before the real one, which comes after the box.
    let found = DIM.captures_iter(log).last()?;
    Some((found[1].parse().ok()?, found[2].parse().ok()?, found[3].parse().ok()?))
}

/// Why a TeX run gave no picture.
#[derive(Debug)]
enum Failure {
    /// The input's fault: a TeX error or a size is kept on disk, a limit
    /// it ran into is not (see `cached`).
    Refused(String),
    /// A passing reason (a tool, the request's time): not kept.
    Passing(String),
}

/// A ```tikz block, split into what goes into the preamble and the picture.
#[derive(Debug, PartialEq, Eq)]
pub struct TikzSource {
    pub preamble: Vec<String>,
    pub picture: String,
}

/// The block's `\usetikzlibrary` and `\usepackage` lines (allowed only at
/// its top, and \usepackage only for TIKZ_PACKAGES and the user's
/// `packages`), and the picture: a whole tikzpicture, or the inside of one.
/// A pasted standalone document's \documentclass and document environment
/// are dropped.
pub fn parse_tikz(source: &str, user_packages: &[String]) -> Result<TikzSource, String> {
    static USEPACKAGE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\\usepackage\s*(\[[^\]]*\])?\s*\{([^{}]*)\}\s*$").unwrap());
    static LIBRARY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\\use(?:tikz|pgfplots)library\s*(?:\[[^\]]*\])?\s*\{[^{}]*\}\s*$").unwrap());
    static WRAPPER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:\\documentclass\s*(?:\[[^\]]*\])?\s*\{[^{}]*\}|\\(?:begin|end)\s*\{document\})\s*$").unwrap()
    });
    static LATE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\\(?:usepackage|RequirePackage|documentclass)(?:[^A-Za-z]|$)").unwrap());
    static DOCUMENT_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\end\s*\{document\}\s*$").unwrap());

    let mut preamble = Vec::new();
    let mut lines = source.lines().peekable();
    while let Some(line) = lines.peek() {
        let text = line.trim();
        if text.is_empty() || text.starts_with('%') || WRAPPER.is_match(text) {
            lines.next();
            continue;
        }
        if LIBRARY.is_match(text) {
            preamble.push(text.to_string());
        } else if let Some(found) = USEPACKAGE.captures(text) {
            for name in found[2].split(',').map(str::trim).filter(|n| !n.is_empty()) {
                if !TIKZ_PACKAGES.contains(&name) && !user_packages.iter().any(|p| p == name) {
                    return Err(format!(
                        "\\usepackage{{{name}}} is not allowed in a tikz block (only pgfplots, circuitikz, tikz-3dplot and the packages option)"
                    ));
                }
            }
            preamble.push(text.to_string());
        } else {
            break;
        }
        lines.next();
    }
    let rest: Vec<&str> = lines.collect();
    let body = DOCUMENT_END.replace(rest.join("\n").trim_end(), "").trim().to_string();
    if LATE.is_match(&body) {
        return Err("\\usepackage is allowed only at the top of a tikz block".into());
    }
    if body.is_empty() {
        return Err("the tikz block is empty".into());
    }
    let picture = if body.contains(r"\begin{tikzpicture}") {
        body
    } else {
        format!("\\begin{{tikzpicture}}\n{body}\n\\end{{tikzpicture}}")
    };
    Ok(TikzSource { preamble, picture })
}

/// What to typeset with TeX, and for a formula RaTeX refused, why it did.
#[derive(Debug, Clone)]
pub enum Job {
    Formula {
        latex: String,
        display: bool,
        ratex_error: String,
    },
    Diagram {
        latex: String,
        display: bool,
    },
    Tikz {
        source: String,
    },
}

/// A picture TeX drew, before it is fitted to the reply: the PNG dvipng or
/// Ghostscript wrote, `depth` pixels of it below the baseline, rastered at
/// `dpi`. It depends on the formula and on what TeX reads (colour, ptPx,
/// packages, macros), never on the cell or the width.
#[derive(Debug, Clone, PartialEq)]
struct Drawn {
    png: Vec<u8>,
    depth: i64,
    dpi: u32,
}

impl Drawn {
    fn ink(&self) -> Result<Ink, String> {
        let (rgba, width, height) = fit::decode(&self.png)?;
        Ok(Ink {
            rgba,
            width,
            height,
            depth: self.depth,
        })
    }
}

/// What the disk cache keeps of a TeX run: the picture before it is
/// fitted (its PNG in base64), or why there is none.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kept {
    Drawn { png: String, depth: i64, dpi: u32 },
    Refused { error: String },
}

impl Kept {
    fn drawn(drawn: &Drawn) -> Kept {
        Kept::Drawn {
            png: base64::engine::general_purpose::STANDARD.encode(&drawn.png),
            depth: drawn.depth,
            dpi: drawn.dpi,
        }
    }
}

/// How a picture is fitted to the reply: a formula on the text baseline,
/// or a ```tikz block on its own.
#[derive(Debug, Clone, Copy)]
enum Fit {
    Formula { display: bool },
    Block,
}

/// Where a format file stands in this request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// Being made: until it is, formulas load the whole preamble.
    Building,
    Ready,
    /// Could not be made or loaded: this request uses the whole preamble.
    Broken,
}

/// The TeX fallback for one request.
pub struct Tex<'a> {
    cfg: &'a Options,
    cell: Cell,
    fg: String,
    tools: Tools,
    deadline: Instant,
    /// Where pictures are kept ($XDG_CACHE_HOME/typeset/tex), or None to
    /// keep none.
    cache_dir: Option<PathBuf>,
    wrote: AtomicBool,
    /// The latex runs this request made, for the tests.
    #[cfg(test)]
    latex_runs: AtomicUsize,
    /// Where format files are kept ($XDG_CACHE_HOME/typeset/fmt), or None
    /// to load the whole preamble every time.
    format_dir: Option<PathBuf>,
    /// The formats this request has met, by path: each is made at most once.
    formats: Arc<Mutex<HashMap<PathBuf, Slot>>>,
    /// The threads making them, waited for before the request ends.
    builders: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

/// Waits for the formats still being made, so none is left half-built.
impl Drop for Tex<'_> {
    fn drop(&mut self) {
        self.wait_for_formats();
    }
}

impl<'a> Tex<'a> {
    pub fn new(cfg: &'a Options, cell: Cell, fg: &str) -> Self {
        Tex {
            cfg,
            cell,
            fg: fg.to_ascii_uppercase().trim_start_matches('#').to_string(),
            tools: Tools::find(),
            deadline: Instant::now() + REQUEST_BUDGET,
            cache_dir: cache::folder(),
            wrote: AtomicBool::new(false),
            #[cfg(test)]
            latex_runs: AtomicUsize::new(0),
            format_dir: cache::base().map(|base| base.join("fmt")),
            formats: Arc::default(),
            builders: Mutex::default(),
        }
    }

    /// This request keeping its pictures in `dir` (None: nowhere) and
    /// making no format, for tests that must not touch the user's cache.
    #[cfg(test)]
    pub fn keeping_in(mut self, dir: Option<PathBuf>) -> Self {
        self.cache_dir = dir;
        self.format_dir = None;
        self
    }

    fn wait_for_formats(&self) {
        let builders = std::mem::take(&mut *lock(&self.builders));
        for builder in builders {
            let _ = builder.join();
        }
    }

    /// The format file of a preamble `head`, named by a hash of the text,
    /// the renderer and the TeX it is built with (see Installed::build):
    /// a format of another preamble or another pdfTeX build is never
    /// loaded. None when there is no TeX build to name or no cache.
    fn format_path(&self, head: &str) -> Option<PathBuf> {
        let dir = self.format_dir.as_ref()?;
        // latex reads the name from its command line.
        dir.to_str()?;
        let build = installed(&self.cfg.packages).build.as_ref()?;
        let key = cache::key(&json!([crate::VERSION, REVISION, head, build]));
        Some(dir.join(format!("{key}.fmt")))
    }

    /// The format to typeset with `head` from, when it is there and every
    /// file it was made from is as it was (checked once per process). When
    /// it is not, a thread starts making it, within `own` (the run's own
    /// limit, as the request waits for it), and this run loads the whole
    /// preamble rather than wait.
    fn format_for(&self, head: &str, own: Duration) -> Option<PathBuf> {
        let path = self.format_path(head)?;
        let mut slots = lock(&self.formats);
        match slots.get(&path) {
            Some(Slot::Ready) => return Some(path),
            Some(Slot::Building | Slot::Broken) => return None,
            None => {}
        }
        if path.is_file() && sources_unchanged(&path) {
            touch(&path);
            slots.insert(path.clone(), Slot::Ready);
            return Some(path);
        }
        let Ok((limit, _)) = self.time_for(own) else {
            return None;
        };
        slots.insert(path.clone(), Slot::Building);
        drop(slots);
        let (head, target, slots) = (head.to_string(), path.clone(), Arc::clone(&self.formats));
        let reads = self.reads();
        let builder = std::thread::Builder::new().spawn(move || {
            let made = build_format(&head, &target, limit, &reads);
            lock(&slots).insert(target, if made { Slot::Ready } else { Slot::Broken });
        });
        match builder {
            Ok(builder) => lock(&self.builders).push(builder),
            Err(_) => {
                lock(&self.formats).insert(path, Slot::Broken);
            }
        }
        None
    }

    /// Deletes a format that would not load; this request goes on without.
    fn drop_format(&self, path: &Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(sources_of(path));
        lock(&self.formats).insert(path.to_path_buf(), Slot::Broken);
    }

    /// Whether a formula RaTeX refused goes to TeX.
    pub fn falls_back(&self) -> bool {
        self.cfg.tex_fallback && self.tools.latex && self.tools.dvipng && self.tools.isolated
    }

    /// What this request's TeX runs may read besides their folder and the
    /// system's programs: the TeX trees, texmf.cnf files and the package
    /// files kpsewhich found, and the folder of the preamble's formats,
    /// which latex loads with -fmt (made by the renderer, never by a run;
    /// left out while it does not exist yet). Any other folder a run reads
    /// is added here.
    fn reads(&self) -> Vec<PathBuf> {
        let mut reads = installed(&self.cfg.packages).reads.clone();
        reads.extend(self.format_dir.iter().cloned());
        reads
    }

    /// The results of `jobs`, in order, a few side by side.
    pub fn run_all(&self, jobs: &[Job]) -> Vec<ItemResult> {
        let results: Mutex<Vec<Option<ItemResult>>> = Mutex::new(vec![None; jobs.len()]);
        let next = AtomicUsize::new(0);
        let workers = jobs.len().min(PARALLEL);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let k = next.fetch_add(1, Ordering::Relaxed);
                        let Some(job) = jobs.get(k) else { break };
                        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run(job)))
                            .unwrap_or_else(|_| ItemResult::failure("renderer failed on this formula"));
                        results.lock().unwrap_or_else(|e| e.into_inner())[k] = Some(outcome);
                    }
                });
            }
        });
        self.wait_for_formats();
        if self.wrote.load(Ordering::Relaxed)
            && let Some(dir) = &self.cache_dir
        {
            cache::prune(dir);
        }
        results
            .into_inner()
            .unwrap_or_else(|e| e.into_inner())
            .into_iter()
            .map(|r| r.unwrap_or_else(|| ItemResult::failure("renderer failed on this formula")))
            .collect()
    }

    fn run(&self, job: &Job) -> ItemResult {
        match job {
            Job::Formula {
                latex,
                display,
                ratex_error,
            } => self.cached(
                "formula",
                Fit::Formula { display: *display },
                latex,
                || self.formula(latex, *display, false),
                |error| after_ratex(ratex_error, error),
            ),
            Job::Diagram { latex, display } => {
                if let Some(error) = self.diagram_blocked() {
                    return ItemResult::failure(error);
                }
                if !has_package(&self.cfg.packages, "tikz-cd") {
                    return ItemResult::failure("tikz-cd is not installed");
                }
                self.cached(
                    "diagram",
                    Fit::Formula { display: *display },
                    latex,
                    || self.formula(latex, *display, true),
                    |e| e,
                )
            }
            Job::Tikz { source } => {
                if !self.cfg.tex_fallback {
                    return ItemResult::failure("tikz pictures need the TeX fallback, which texFallback turns off");
                }
                let missing = self.tools.missing_for_pictures();
                if !missing.is_empty() {
                    return ItemResult::failure(format!(
                        "tikz pictures need TeX Live and Ghostscript: {} not found",
                        missing.join(", ")
                    ));
                }
                if !self.tools.isolated {
                    return ItemResult::failure(format!("tikz pictures need TeX, which is off: {UNISOLATED}"));
                }
                let parsed = match parse_tikz(source, &self.cfg.packages) {
                    Ok(parsed) => parsed,
                    Err(error) => return ItemResult::failure(error),
                };
                self.cached("tikz", Fit::Block, source, || self.tikz(&parsed), |e| e)
            }
        }
    }

    /// What `job` comes to without a TeX run, if that is known at once: a
    /// picture the disk cache holds, or a tikz-cd diagram this request
    /// cannot draw. None when TeX must run (always for a ```tikz block).
    /// Never asks kpsewhich, which takes longer than RaTeX's whole batch:
    /// a refusal on disk is filed under the packages it finds, and whether
    /// tikz-cd is installed is left to the TeX run.
    pub fn ready(&self, job: &Job) -> Option<ItemResult> {
        match job {
            Job::Formula {
                latex,
                display,
                ratex_error,
            } => self.kept("formula", Fit::Formula { display: *display }, latex, |error| {
                after_ratex(ratex_error, error)
            }),
            Job::Diagram { latex, display } => match self.diagram_blocked() {
                Some(error) => Some(ItemResult::failure(error)),
                None => self.kept("diagram", Fit::Formula { display: *display }, latex, |e| e),
            },
            Job::Tikz { .. } => None,
        }
    }

    /// Why this request cannot draw a tikz-cd diagram, short of whether
    /// tikz-cd is installed.
    fn diagram_blocked(&self) -> Option<String> {
        if !self.cfg.tex_fallback {
            return Some("tikz-cd needs the TeX fallback, which texFallback turns off".into());
        }
        let missing = self.tools.missing_for_pictures();
        if !missing.is_empty() {
            return Some(format!(
                "tikz-cd needs TeX Live, dvips and Ghostscript: {} not found",
                missing.join(", ")
            ));
        }
        (!self.tools.isolated).then(|| format!("tikz-cd needs TeX, which is off: {UNISOLATED}"))
    }

    /// The picture the disk cache holds for `latex`, fitted to this
    /// request; None when it holds none (an entry that will not decode is
    /// none: it is made again).
    fn kept(&self, kind: &str, fit: Fit, latex: &str, explain: impl Fn(String) -> String) -> Option<ItemResult> {
        let display = match fit {
            Fit::Formula { display } => display,
            Fit::Block => true,
        };
        let key = cache::key(&self.key_parts(kind, display, latex, Value::Null));
        let Kept::Drawn { png, depth, dpi } = cache::get(self.cache_dir.as_deref()?, &key)? else {
            return None;
        };
        let png = base64::engine::general_purpose::STANDARD.decode(png).ok()?;
        let ink = (Drawn { png, depth, dpi }).ink().ok()?;
        Some(self.fit(&ink, dpi, fit, explain))
    }

    /// `make`'s picture, from the disk cache when it holds it, fitted to
    /// this request's cell and width; a failure's text through `explain`.
    /// The cache keeps the picture before it is fitted, so a hit is fitted
    /// as a fresh one is, and only refusals that depend on the input alone.
    /// A picture stays right when a package is installed later, a refusal
    /// may not (the package was missing), so a refusal is filed under the
    /// installed packages too; a picture is found without asking kpsewhich.
    fn cached(
        &self,
        kind: &str,
        fit: Fit,
        latex: &str,
        make: impl FnOnce() -> Result<Drawn, Failure>,
        explain: impl Fn(String) -> String,
    ) -> ItemResult {
        let dir = self.cache_dir.as_deref();
        let display = match fit {
            Fit::Formula { display } => display,
            Fit::Block => true,
        };
        let picture_key = cache::key(&self.key_parts(kind, display, latex, Value::Null));
        if let Some(found) = self.kept(kind, fit, latex, &explain) {
            return found;
        }
        let mut found: Vec<&String> = installed(&self.cfg.packages).names.iter().collect();
        found.sort();
        let refusal_key = cache::key(&self.key_parts(kind, display, latex, json!(found)));
        if let Some(Kept::Refused { error }) = dir.and_then(|dir| cache::get(dir, &refusal_key)) {
            return ItemResult::failure(explain(error));
        }
        let made = make().and_then(|drawn| {
            let ink = drawn.ink().map_err(Failure::Refused)?;
            Ok((drawn, ink))
        });
        let (outcome, kept) = match made {
            Ok((drawn, ink)) => {
                let kept = (Kept::drawn(&drawn), &picture_key);
                (Ok((ink, drawn.dpi)), Some(kept))
            }
            Err(Failure::Refused(error)) => {
                // As in the old backend, a TeX error or a size is kept (here
                // a page past MAX_PIXELS: too large for the reply is decided
                // by fit); a time or memory limit may be the machine's
                // (busy, a cold TeX Live) and is not.
                let lasting = error.starts_with('!') || error.starts_with("too large");
                let kept = lasting.then(|| (Kept::Refused { error: error.clone() }, &refusal_key));
                (Err(error), kept)
            }
            Err(Failure::Passing(error)) => return ItemResult::failure(error),
        };
        if let (Some(dir), Some((kept, key))) = (dir, kept)
            && cache::put(dir, key, &kept)
        {
            self.wrote.store(true, Ordering::Relaxed);
        }
        match outcome {
            Ok((ink, dpi)) => self.fit(&ink, dpi, fit, explain),
            Err(error) => ItemResult::failure(explain(error)),
        }
    }

    /// `ink`, rastered at `dpi`, fitted to this request's cell and width.
    /// A picture too large for them fails here, through `explain`, and is
    /// drawn once the reply is wide enough.
    fn fit(&self, ink: &Ink, dpi: u32, fit: Fit, explain: impl FnOnce(String) -> String) -> ItemResult {
        let ratio = f64::from(dpi) / 72.27 / self.cfg.pt_px;
        let fitted = match fit {
            Fit::Formula { display } => fit::fit_at(ink, ratio, display, self.cfg, self.cell),
            Fit::Block => fit::fit_block(ink, ratio, self.cfg, self.cell, TIKZ_ROWS),
        };
        match fitted {
            ItemResult::Failure { error } => ItemResult::failure(explain(error)),
            picture => picture.by("tex"),
        }
    }

    /// Everything a TeX picture depends on (`installed`: the packages TeX
    /// Live has, for a refusal; null for a picture). Not the cell, the
    /// baseline, minShrink, thicken or maxColumns: they only change how the
    /// picture is fitted.
    fn key_parts(&self, kind: &str, display: bool, latex: &str, installed: Value) -> Value {
        let cfg = self.cfg;
        json!([
            crate::VERSION,
            REVISION,
            kind,
            display,
            latex,
            self.fg,
            cfg.pt_px,
            cfg.packages,
            cfg.macros,
            installed,
        ])
    }

    /// A run's time limit: its own, or what is left of the request's.
    fn time_for(&self, own: Duration) -> Result<(Duration, bool), Failure> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left < Duration::from_millis(200) {
            return Err(Failure::Passing(
                "timeout: the TeX time of this batch is used up".into(),
            ));
        }
        Ok(if left < own { (left, true) } else { (own, false) })
    }

    /// The preamble, up to and with \begin{document}; `extra` lines come
    /// after the built-in packages.
    fn preamble(&self, extra: &[String]) -> String {
        self.head(extra) + "\\begin{document}\n"
    }

    /// The preamble up to \begin{document}: what a format holds.
    fn head(&self, extra: &[String]) -> String {
        let have = &installed(&self.cfg.packages).names;
        let has = |name: &str| have.contains(&format!("{name}.sty"));
        let mut lines = vec![r"\documentclass[10pt]{article}".to_string()];
        for (name, options) in PACKAGES {
            if !has(name) {
                continue;
            }
            if *name == "stmaryrd" {
                lines.push(STMARYRD_BEFORE.into());
            }
            lines.push(format!(r"\usepackage{options}{{{name}}}"));
            if *name == "stmaryrd" {
                lines.push(STMARYRD_AFTER.into());
            }
        }
        lines.extend(extra.iter().cloned());
        for name in &self.cfg.packages {
            if has(name) {
                lines.push(format!(r"\usepackage{{{name}}}"));
            }
        }
        lines.push(r"\usepackage[active,tightpage]{preview}".into());
        if !self.cfg.macros.is_empty() {
            // The user's definitions win over a package's (physics defines
            // \Tr, \abs, \qty): each name they define is first \let to
            // \relax, which LaTeX takes as not defined. \relax ends a
            // definition left open-ended.
            lines.push(user_first(&self.cfg.macros));
            lines.push(self.cfg.macros.clone());
            lines.push(r"\relax".into());
        }
        if has("xcolor") {
            let pairs: Vec<&str> = CSS_COLOURS.split_whitespace().collect();
            lines.push(
                pairs
                    .chunks(2)
                    .map(|pair| {
                        format!(
                            r"\providecolor{{{}}}{{HTML}}{{{}}}",
                            pair[0],
                            pair[1].to_ascii_uppercase()
                        )
                    })
                    .collect(),
            );
        }
        lines.push(unicode_math());
        lines.push(COMPAT.into());
        lines.push(r"\pagestyle{empty}".into());
        lines.join("\n") + "\n"
    }

    /// The CJK environment around `text` when it has CJK and CJKutf8 is
    /// there: Korean for Hangul, Japanese for kana, else Simplified Chinese.
    fn cjk(&self, text: &str) -> (String, String) {
        let have = &installed(&self.cfg.packages).names;
        if !crate::fonts::needs_cjk(text) || !have.contains("CJKutf8.sty") {
            return (String::new(), String::new());
        }
        let hangul = text
            .chars()
            .any(|c| matches!(c as u32, 0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF));
        let kana = text
            .chars()
            .any(|c| matches!(c as u32, 0x3040..=0x30FF | 0x31F0..=0x31FF));
        let font = if hangul && have.contains("c70mj.fd") {
            "mj"
        } else if kana && have.contains("c70ipxm.fd") {
            "ipxm"
        } else {
            "gbsn"
        };
        (format!("\\begin{{CJK}}{{UTF8}}{{{font}}}"), r"\end{CJK}".into())
    }

    /// The colour the picture is drawn in: xcolor writes its own colour,
    /// which makes dvipng ignore -fg, so it is set in the document too.
    fn colour(&self) -> String {
        if installed(&self.cfg.packages).names.contains("xcolor.sty") {
            format!(r"\color[HTML]{{{}}}", self.fg)
        } else {
            String::new()
        }
    }

    fn full_dpi(&self) -> f64 {
        self.cfg.pt_px * 72.27 * f64::from(SUPERSAMPLE)
    }

    /// The dpi to raster a page of `w` x `h` pt at: the full scale, or less
    /// for one that would raster past MAX_PIXELS. Never less for a narrow
    /// reply: fit.rs scales the picture down, so one raster serves every
    /// cell size and width.
    fn dpi_for(&self, w: f64, h: f64) -> u32 {
        let full = self.full_dpi();
        let area = (w * h * (full / 72.27).powi(2)).max(1.0);
        let fits = (0.8 * MAX_PIXELS as f64 / area).sqrt();
        (full * fits.min(1.0)).round().max(1.0) as u32
    }

    /// Writes f.tex and runs latex on it, from `format` when given (then
    /// the document starts at \begin{document}): the log, or why there is
    /// none.
    fn latex(&self, dir: &Workdir, document: &str, own: Duration, format: Option<&Path>) -> Result<String, Failure> {
        std::fs::write(dir.file("f.tex"), document)
            .map_err(|e| Failure::Passing(format!("renderer could not write the TeX file: {e}")))?;
        let (limit, by_budget) = self.time_for(own)?;
        // pdfTeX takes the format's name as its program name too, which
        // picks the settings of texmf.cnf (font memory, search paths):
        // -progname keeps those of latex, as a run without a format has.
        let format = format.map(|path| [format!("-fmt={}", path.display()), "-progname=latex".to_string()]);
        let argv: Vec<&str> = ["latex"]
            .into_iter()
            .chain(format.iter().flatten().map(String::as_str))
            .chain([
                "-no-shell-escape",
                "-interaction=nonstopmode",
                "-halt-on-error",
                "f.tex",
            ])
            .collect();
        #[cfg(test)]
        self.latex_runs.fetch_add(1, Ordering::Relaxed);
        let outcome = sandbox::run(&argv, &dir.path, limit, None, Reads::Tex(&self.reads()));
        let log = sandbox::read_text(&dir.file("f.log"), LOG_READ).unwrap_or_default();
        match outcome {
            Outcome::TimedOut if by_budget => Err(Failure::Passing(
                "timeout: the TeX time of this batch is used up".into(),
            )),
            Outcome::TimedOut => Err(Failure::Refused(format!("TeX took longer than {} s", own.as_secs()))),
            Outcome::TooMuchOutput => Err(Failure::Refused("TeX wrote too much".into())),
            Outcome::NotStarted => Err(Failure::Passing("renderer could not start latex".into())),
            _ if first_error(&log).is_some() => Err(Failure::Refused(first_error(&log).unwrap_or_default())),
            Outcome::Signalled => Err(Failure::Refused("TeX stopped at its memory or file size limit".into())),
            Outcome::Exited(0) => Ok(log),
            // Stopped before it wrote an error to the log: a file it may not
            // open (kpathsea's "latex: /etc/hostname: Permission denied"), a
            // format it cannot make. The reason is on stderr.
            Outcome::Exited(code) => Err(Failure::Refused(match last_line(dir) {
                Some(reason) => format!("latex exited {code}: {reason}{}", package_hint(&reason)),
                None => format!("latex exited {code}"),
            })),
        }
    }

    /// A formula typeset by TeX: through dvipng, or for a tikz-cd diagram
    /// (`diagram`) through dvips and Ghostscript.
    fn formula(&self, latex: &str, display: bool, diagram: bool) -> Result<Drawn, Failure> {
        let dir = Workdir::new().map_err(|e| Failure::Passing(format!("renderer could not make a folder: {e}")))?;
        let style = if display { r"\displaystyle" } else { r"\textstyle" };
        let border = if !diagram && OVERHANG.is_match(latex) {
            OVERHANG_BORDER_PT
        } else {
            BORDER_PT
        };
        let (cjk_open, cjk_close) = self.cjk(latex);
        let colour = self.colour();
        // The newline ends a trailing comment. A diagram is no macro
        // argument (\sbox's would fix the catcode of its &), and is
        // typeset again for its page rather than reused from the box.
        let (open, draw) = if diagram {
            (r"\setbox0\hbox{", format!("{{{colour}${style} {latex}\n$}}"))
        } else {
            (r"\sbox0{", r"\usebox0".to_string())
        };
        let head = self.head(&formula_extra(diagram));
        let body = format!(
            "\\begin{{document}}\n{cjk_open}\\setlength\\PreviewBorder{{{border}pt}}\\begin{{preview}}{open}{colour}${style} {latex}\n$}}\
             \\typeout{{TSDIM \\the\\wd0,\\the\\ht0,\\the\\dp0}}{draw}\\end{{preview}}{cjk_close}\n\\end{{document}}\n",
        );
        let own = if diagram { PICTURE_TIMEOUT } else { FORMULA_TIMEOUT };
        let log = match self.format_for(&head, own) {
            Some(format) => match self.latex(&dir, &body, own, Some(&format)) {
                // TeX opens the log as it starts on f.tex: with none, the
                // format did not load (cut short, corrupt, another
                // pdfTeX's, deleted). A TeX error has a log and stands.
                Err(Failure::Refused(_)) if !dir.file("f.log").exists() => {
                    self.drop_format(&format);
                    self.latex(&dir, &(head + &body), own, None)?
                }
                run => run?,
            },
            None => self.latex(&dir, &(head + &body), own, None)?,
        };
        let (wd, ht, dp) = measured(&log).ok_or_else(|| Failure::Refused("TeX made no page".into()))?;
        let dpi = self.dpi_for(wd + 2.0 * border, ht + dp + 2.0 * border);
        if diagram {
            self.diagram_page(&dir, dpi, dp + border)
        } else {
            // dvipng reads the image a PSfile special names itself, from
            // any path it may read: Landlock keeps it from most, but not
            // from the TeX trees or the system's files, and is missing on
            // macOS.
            let dvi = std::fs::read(dir.file("f.dvi")).map_err(|_| Failure::Refused("TeX made no page".into()))?;
            match specials(&dvi) {
                Some(found) if !found.iter().any(|special| loads_a_file(special)) => {}
                Some(_) => {
                    return Err(Failure::Refused(
                        "the formula includes a file (a PSfile special), which is not drawn".into(),
                    ));
                }
                None => return Err(Failure::Refused("TeX made a page the renderer cannot read".into())),
            }
            self.dvipng(&dir, dpi)
        }
    }

    /// Page 1 of f.dvi through dvipng, with its depth below the baseline.
    fn dvipng(&self, dir: &Workdir, dpi: u32) -> Result<Drawn, Failure> {
        let [r, g, b] = crate::detect::rgb(&format!("#{}", self.fg));
        let fg = format!("rgb {r:.4} {g:.4} {b:.4}");
        let resolution = dpi.to_string();
        let argv = [
            "dvipng",
            "-T",
            "tight",
            "-bg",
            "Transparent",
            "--depth",
            "-z",
            "1",
            // No formula needs PostScript: Ghostscript is never started for it.
            "--noghostscript",
            "-D",
            &resolution,
            "-fg",
            &fg,
            "-o",
            "p%d.png",
            "f.dvi",
        ];
        let outcome = sandbox::run(
            &argv,
            &dir.path,
            TOOL_TIMEOUT,
            Some("dvipng.out"),
            Reads::Tex(&self.reads()),
        );
        if !outcome.ok() {
            return Err(tool_failed("dvipng", outcome, dir));
        }
        missing_font(dir)?;
        static DEPTH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[1[^\[\]]*?depth=(-?\d+)").unwrap());
        let out = sandbox::read_text(&dir.file("dvipng.out"), 1 << 20).unwrap_or_default();
        let depth: i64 = DEPTH
            .captures(&out)
            .and_then(|c| c[1].parse().ok())
            .ok_or_else(|| Failure::Passing("dvipng gave no depth".into()))?;
        let png = std::fs::read(dir.file("p1.png")).map_err(|_| Failure::Passing("dvipng drew nothing".into()))?;
        Ok(Drawn { png, depth, dpi })
    }

    /// Page 1 of f.dvi through Ghostscript, `below` pt of it under the
    /// baseline (the box's depth and the border): Ghostscript reports no
    /// depth, and its page is the tight page preview set.
    fn diagram_page(&self, dir: &Workdir, dpi: u32, below: f64) -> Result<Drawn, Failure> {
        let png = self.ghostscript(dir, dpi)?;
        Ok(Drawn {
            png,
            depth: (below * f64::from(dpi) / 72.27).round() as i64,
            dpi,
        })
    }

    /// Page 1 of f.dvi through dvips (-R2: no shell, no absolute paths) and
    /// Ghostscript (-dSAFER), as a PNG with a transparent background.
    fn ghostscript(&self, dir: &Workdir, dpi: u32) -> Result<Vec<u8>, Failure> {
        let reads = self.reads();
        let dvips = sandbox::run(
            &["dvips", "-q", "-R2", "-o", "f.ps", "f.dvi"],
            &dir.path,
            TOOL_TIMEOUT,
            None,
            Reads::Tex(&reads),
        );
        if !dvips.ok() {
            return Err(tool_failed("dvips", dvips, dir));
        }
        missing_font(dir)?;
        let resolution = format!("-r{dpi}");
        // The whole page in memory (4 bytes a pixel): a large one is
        // otherwise drawn in bands through a temporary file, which passes
        // the sandbox's file size limit.
        let bitmap = format!("-dMaxBitmap={}", MAX_PIXELS * 4);
        let gs = sandbox::run(
            &[
                "gs",
                "-dSAFER",
                "-dBATCH",
                "-dNOPAUSE",
                "-dQUIET",
                "-dLastPage=1",
                "-sDEVICE=pngalpha",
                &resolution,
                &bitmap,
                "-dTextAlphaBits=4",
                "-dGraphicsAlphaBits=4",
                "-sOutputFile=p1.png",
                "f.ps",
            ],
            &dir.path,
            TOOL_TIMEOUT,
            None,
            Reads::Tex(&reads),
        );
        if !gs.ok() {
            return Err(tool_failed("Ghostscript", gs, dir));
        }
        std::fs::read(dir.file("p1.png")).map_err(|_| Failure::Passing("Ghostscript drew nothing".into()))
    }

    /// A ```tikz block, in the terminal's text colour (black too, which a
    /// dark terminal would hide); fit.rs scales it down to the reply's
    /// width and at most TIKZ_ROWS rows.
    fn tikz(&self, source: &TikzSource) -> Result<Drawn, Failure> {
        let dir = Workdir::new().map_err(|e| Failure::Passing(format!("renderer could not make a folder: {e}")))?;
        let mut extra = vec![r"\usepackage{tikz}".to_string()];
        extra.extend(source.preamble.iter().cloned());
        let colour = self.colour();
        let black = if colour.is_empty() {
            String::new()
        } else {
            format!(r"\definecolor{{black}}{{HTML}}{{{}}}", self.fg)
        };
        let (cjk_open, cjk_close) = self.cjk(&source.picture);
        let document = format!(
            "{preamble}{cjk_open}\\setlength\\PreviewBorder{{{PICTURE_BORDER_PT}pt}}\\begin{{preview}}{colour}{black}%\n\
             \\setbox0\\hbox{{%\n{picture}%\n}}\\typeout{{TSDIM \\the\\wd0,\\the\\ht0,\\the\\dp0}}\\box0\\end{{preview}}{cjk_close}\n\\end{{document}}\n",
            preamble = self.preamble(&extra),
            picture = source.picture,
        );
        // No format: a block's libraries and packages are its own.
        let log = self.latex(&dir, &document, PICTURE_TIMEOUT, None)?;
        let (wd, ht, dp) = measured(&log).ok_or_else(|| Failure::Refused("TeX made no page".into()))?;
        let page = 2.0 * PICTURE_BORDER_PT;
        let dpi = self.dpi_for(wd + page, ht + dp + page);
        let png = self.ghostscript(&dir, dpi)?;
        Ok(Drawn { png, depth: 0, dpi })
    }
}

/// The \DeclareUnicodeCharacter lines for UNICODE_MATH. As in the old
/// backend, only what TeX reads as math (\circ, the ^ of °) is wrapped in
/// \ensuremath; a plain letter (Α as A) stays upright in \text. The en dash
/// keeps its text form in text; the thin spaces are spaces in both.
fn unicode_math() -> String {
    let pairs: Vec<&str> = UNICODE_MATH.split_whitespace().collect();
    let mut out: String = pairs
        .chunks(2)
        .map(|pair| {
            let code = pair[0].chars().next().map_or(0, u32::from);
            let tex = pair[1];
            match code {
                0x2013 => r"\DeclareUnicodeCharacter{2013}{\TextOrMath{\textendash}{-}}".to_string(),
                _ if tex.contains(['\\', '^', '_']) => {
                    format!(r"\DeclareUnicodeCharacter{{{code:04X}}}{{\ensuremath{{{tex}}}}}")
                }
                _ => format!(r"\DeclareUnicodeCharacter{{{code:04X}}}{{{tex}}}"),
            }
        })
        .collect();
    out.push_str(r"\DeclareUnicodeCharacter{2009}{\,}\DeclareUnicodeCharacter{202F}{\,}");
    out
}

/// `\let` each command the user's macros define to `\relax`, which LaTeX
/// takes as not defined, so their \newcommand wins over a package's.
fn user_first(macros: &str) -> String {
    static DEFINES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\\(?:newcommand|DeclareMathOperator|DeclarePairedDelimiter(?:XPP|X)?)\s*\*?\s*\{?\s*(\\[A-Za-z]+)")
            .unwrap()
    });
    let mut seen = Vec::new();
    for found in DEFINES.captures_iter(macros) {
        let name = found[1].to_string();
        if !seen.contains(&name) {
            seen.push(name);
        }
    }
    seen.iter().map(|name| format!(r"\let{name}\relax")).collect()
}

/// The error of a formula RaTeX refused and TeX failed on: both reasons,
/// or TeX's alone when RaTeX's is not known.
fn after_ratex(ratex_error: &str, error: String) -> String {
    if ratex_error.is_empty() {
        format!("TeX: {error}")
    } else {
        format!("{ratex_error}; TeX: {error}")
    }
}

/// The lines a formula's preamble adds to the built-in packages, or a
/// tikz-cd diagram's: two preambles, two formats.
fn formula_extra(diagram: bool) -> Vec<String> {
    if diagram {
        vec![r"\usepackage{tikz-cd}".to_string()]
    } else {
        // dvipng draws nothing for a mirrored, scaled or rotated box (its
        // specials are PostScript): the content, as is.
        vec![MIRRORLESS.to_string()]
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Makes the format of a preamble `head` at `target`: latex -ini loads
/// LaTeX's format, reads the preamble and dumps, in a work folder with the
/// limits of any run, reading what a formula's run may (`reads`). The
/// files it read (-recorder lists them) are kept beside it with their
/// stamps, as `<key>.deps`: the key names only the packages the preamble
/// asks for, not the files they read in turn. Each file is copied next to
/// `target` under a temporary name, then renamed, so no run, here or in
/// another renderer, reads half a format; the format goes first, so a
/// format is never found beside the list of a newer one. Its job is named
/// f, as a formula's is, in case a package keeps \jobname. False when it
/// could not be made.
fn build_format(head: &str, target: &Path, limit: Duration, reads: &[PathBuf]) -> bool {
    let Some(folder) = target.parent() else {
        return false;
    };
    let Ok(dir) = Workdir::new() else {
        return false;
    };
    if std::fs::write(dir.file("f.tex"), format!("{head}\\dump\n")).is_err() {
        return false;
    }
    let started = SystemTime::now();
    let argv = [
        "latex",
        "-ini",
        "-recorder",
        "-jobname=f",
        "-no-shell-escape",
        "-interaction=nonstopmode",
        "-halt-on-error",
        "&latex",
        "f.tex",
    ];
    if !sandbox::run(&argv, &dir.path, limit, None, Reads::Tex(reads)).ok() {
        return false;
    }
    let Ok(bytes) = std::fs::read(dir.file("f.fmt")) else {
        return false;
    };
    let Some(sources) = sources_read(&dir, started) else {
        return false;
    };
    let made = !bytes.is_empty()
        && cache::private_dir(folder)
        && install(target, &bytes)
        && install(&sources_of(target), sources.to_string().as_bytes());
    if made {
        prune_formats(folder);
    }
    made
}

/// Writes `bytes` to `target` by a private temporary file renamed.
fn install(target: &Path, bytes: &[u8]) -> bool {
    let (Some(folder), Some(name)) = (target.parent(), target.file_name()) else {
        return false;
    };
    let tmp = folder.join(format!(
        ".{}.{}.{:?}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        std::thread::current().id()
    ));
    if cache::write_private(&tmp, bytes).is_err() || std::fs::rename(&tmp, target).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// The list of the files a format was made from, beside it.
fn sources_of(format: &Path) -> PathBuf {
    format.with_extension("deps")
}

/// The stamps of the files the format dump in `dir` read, from its f.fls:
/// those found by search, with absolute paths (f.tex, in the work folder,
/// is named by a relative one), texmf.cnf and latex.fmt among them. None
/// when there is no list, or a file changed while the dump ran (its
/// change time, which a copy that keeps the old modified time sets too,
/// is not before the start): the format may hold either version.
fn sources_read(dir: &Workdir, started: SystemTime) -> Option<Value> {
    use std::os::unix::fs::MetadataExt;
    let list = sandbox::read_text(&dir.file("f.fls"), LOG_READ)?;
    let files: std::collections::BTreeSet<&Path> = list
        .lines()
        .filter_map(|line| line.strip_prefix("INPUT "))
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .collect();
    let start = started.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    let mut stamps = Vec::new();
    for file in files {
        let meta = std::fs::metadata(file).ok()?;
        let changed = Duration::new(
            u64::try_from(meta.ctime()).ok()?,
            u32::try_from(meta.ctime_nsec()).ok()?,
        );
        if changed >= start {
            return None;
        }
        stamps.push(stamp(file)?);
    }
    (!stamps.is_empty()).then_some(Value::Array(stamps))
}

/// Whether every file the format at `format` was made from has the stamp
/// it had then: a hundred or two stats. False without the list.
fn sources_unchanged(format: &Path) -> bool {
    let Some(list) = sandbox::read_text(&sources_of(format), 1 << 20) else {
        return false;
    };
    let Ok(stamps) = serde_json::from_str::<Vec<Value>>(&list) else {
        return false;
    };
    !stamps.is_empty()
        && stamps.iter().all(|old| {
            old.get(0)
                .and_then(Value::as_str)
                .is_some_and(|path| stamp(Path::new(path)).as_ref() == Some(old))
        })
}

/// Marks a file as used now: pruned last.
fn touch(path: &Path) {
    let _ = std::fs::File::options()
        .append(true)
        .open(path)
        .and_then(|file| file.set_modified(SystemTime::now()));
}

/// Keeps the MAX_FORMATS formats used last with their lists of files, and
/// deletes the lists of formats gone and temporary files a killed renderer
/// left.
fn prune_formats(folder: &Path) {
    let Ok(listing) = std::fs::read_dir(folder) else {
        return;
    };
    let now = SystemTime::now();
    let mut formats = Vec::new();
    for entry in listing.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let orphan = name.ends_with(".deps") && !entry.path().with_extension("fmt").exists();
        let stale = name.ends_with(".tmp") && now.duration_since(modified).is_ok_and(|age| age > STALE_TMP);
        if name.ends_with(".fmt") {
            formats.push((modified, entry.path()));
        } else if orphan || stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    formats.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (_, path) in formats.into_iter().skip(MAX_FORMATS) {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(sources_of(&path));
    }
}

/// Why the test formula or diagram of `--check` gave no picture. A
/// deferred answer is no picture either: the test fails.
fn probe_failure(probe: Result<ItemResult, Failure>) -> Option<String> {
    match probe {
        Ok(ItemResult::Failure { error }) | Err(Failure::Refused(error) | Failure::Passing(error)) => Some(error),
        Ok(ItemResult::Deferred { .. }) => Some("deferred, not drawn".into()),
        Ok(ItemResult::Picture { .. } | ItemResult::Drawing { .. }) => None,
    }
}

/// What `--check` reports about TeX: the tools, tikz-cd, the user's
/// packages TeX lacks, TeX turned off for want of Landlock, a test
/// formula through TeX, and a test diagram through dvips and Ghostscript,
/// which a formula never reaches (a gs whose libraries a run may not
/// load fails there alone).
pub fn health(cfg: &Options, cell: Cell, fg: &str) -> (Value, Vec<String>) {
    let tools = Tools::find();
    let mut problems = Vec::new();
    let mut tikz_cd = false;
    let mut works = Value::Null;
    if tools.latex && !tools.isolated {
        // Not "on" in /typeset status: no formula goes to TeX.
        works = Value::Bool(false);
        problems.push(format!("TeX fallback is off: {UNISOLATED}"));
    }
    if tools.latex && tools.isolated {
        tikz_cd = has_package(&cfg.packages, "tikz-cd");
        for name in REQUIRED {
            if !has_package(&cfg.packages, name) {
                problems.push(format!("TeX fallback: LaTeX package {name} not found"));
            }
        }
        for name in &cfg.packages {
            if !has_package(&cfg.packages, name) {
                problems.push(format!("LaTeX package {name} (in packages) not found"));
            }
        }
        if cfg.tex_fallback && tools.dvipng && problems.is_empty() {
            let tex = Tex::new(cfg, cell, fg);
            // Fitted as a request's picture is, so a page too large for
            // this cell fails here too.
            let drawn = |latex: &str, display: bool, diagram: bool| {
                tex.formula(latex, display, diagram).and_then(|drawn| {
                    let ink = drawn.ink().map_err(Failure::Refused)?;
                    Ok(tex.fit(&ink, drawn.dpi, Fit::Formula { display }, |e| e))
                })
            };
            let probe = drawn("x^2", false, false);
            works = Value::Bool(matches!(probe, Ok(ItemResult::Picture { .. })));
            if let Some(error) = probe_failure(probe) {
                problems.push(format!("TeX fallback test failed: {error}"));
            } else if tikz_cd && tools.dvips && tools.gs {
                let probe = drawn(r"\begin{tikzcd} A \arrow[r] & B \end{tikzcd}", true, true);
                if let Some(error) = probe_failure(probe) {
                    problems.push(format!("tikz-cd test failed: {error}"));
                }
            }
        }
    }
    for name in &cfg.bad_packages {
        problems.push(format!("packages: {name} is not a package name"));
    }
    let report = json!({
        "latex": tools.latex,
        "dvipng": tools.dvipng,
        "dvips": tools.dvips,
        "gs": tools.gs,
        "tikzCd": tikz_cd,
        "works": works,
    });
    (report, problems)
}

/// Why `tool` (dvipng, dvips, Ghostscript) gave no picture: how it ended,
/// and when it exited, the last line it printed to stderr. An exit status
/// alone does not say that ld.so could not load its libraries (127) or
/// what Ghostscript stopped at.
fn tool_failed(tool: &str, outcome: Outcome, dir: &Workdir) -> Failure {
    Failure::Passing(match (outcome, last_line(dir)) {
        (Outcome::Exited(_), Some(reason)) => format!("{tool} {outcome}: {reason}"),
        _ => format!("{tool} {outcome}"),
    })
}

/// The last line the last run in `dir` printed to stderr, cut to a length
/// an error shows whole.
/// What to do when TeX may not open a package file: one of the user's
/// packages loads another of theirs that `packages` does not list, so no
/// rule lets TeX read it.
fn package_hint(reason: &str) -> &'static str {
    if reason.ends_with("Permission denied") && reason.contains(".sty:") {
        " (a package of yours that another loads must be listed in packages too)"
    } else {
        ""
    }
}

fn last_line(dir: &Workdir) -> Option<String> {
    let stderr = sandbox::read_text(&dir.file(sandbox::STDERR), LOG_READ)?;
    let line = stderr.lines().map(str::trim).rfind(|line| !line.is_empty())?;
    Some(crate::protocol::printable(line).chars().take(200).collect())
}

/// A font the last run in `dir`, dvipng or dvips, found no bitmap for and
/// could not make (a font with only a Metafont source, when mktexpk is
/// off or fails): dvipng leaves its glyphs blank and dvips draws them in
/// cmr10 or leaves them blank, and both exit 0, saying so only on stderr.
/// Such a picture is wrong, so it is not drawn and not kept.
fn missing_font(dir: &Workdir) -> Result<(), Failure> {
    let stderr = sandbox::read_text(&dir.file(sandbox::STDERR), LOG_READ).unwrap_or_default();
    match missing_font_in(&stderr) {
        Some(font) => Err(Failure::Passing(format!(
            "no bitmap of the font {font} could be found or made"
        ))),
        None => Ok(()),
    }
}

/// The font dvipng's or dvips's `stderr` says it drew blank or in another
/// font. A bitmap at another size, scaled, is drawn.
fn missing_font_in(stderr: &str) -> Option<&str> {
    // dvipng: "font bbm10 at 2400 dpi not found, characters will be left
    // blank", "font X not found, using Y at 600 dpi instead" (not "using
    // 600 dpi instead"); dvips: "PK font bbm10 not found; using cmr10",
    // "Font bbm10 not found; characters will be left blank.".
    static MISSING: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)font (\S+)(?: at \d+(?: dpi)?)? not found[,;] (?:characters will be left blank|using [^\d\s])")
            .unwrap()
    });
    Some(MISSING.captures(stderr)?.get(1)?.as_str())
}

/// Whether dvipng would read a file for this special: PSfile= (any case)
/// names an image it loads itself; the PostScript ones need Ghostscript,
/// which it never starts here.
fn loads_a_file(special: &[u8]) -> bool {
    special.windows(6).any(|w| w.eq_ignore_ascii_case(b"psfile"))
}

/// The text of every special (`xxx`) in a DVI file, or None when it is not
/// one this reads to its postamble.
fn specials(dvi: &[u8]) -> Option<Vec<&[u8]>> {
    let mut found = Vec::new();
    let mut at = 0usize;
    let int = |at: usize, n: usize| -> Option<usize> {
        let bytes = dvi.get(at..at + n)?;
        Some(bytes.iter().fold(0usize, |v, &b| (v << 8) | usize::from(b)))
    };
    loop {
        let op = *dvi.get(at)?;
        at += 1;
        at += match op {
            0..=127 | 138 | 140..=142 | 147 | 152 | 161 | 166 | 171..=234 => 0,
            128..=131 => usize::from(op - 127), // set1-4
            133..=136 => usize::from(op - 132), // put1-4
            143..=146 => usize::from(op - 142), // right1-4
            148..=151 => usize::from(op - 147), // w1-4
            153..=156 => usize::from(op - 152), // x1-4
            157..=160 => usize::from(op - 156), // down1-4
            162..=165 => usize::from(op - 161), // y1-4
            167..=170 => usize::from(op - 166), // z1-4
            235..=238 => usize::from(op - 234), // fnt1-4
            132 | 137 => 8,                     // set_rule, put_rule
            139 => 44,                          // bop
            239..=242 => {
                // xxx1-4: k bytes of length, then the special
                let k = usize::from(op - 238);
                let len = int(at, k)?;
                found.push(dvi.get(at + k..at + k + len)?);
                k + len
            }
            243..=246 => {
                // fnt_def1-4: k, checksum, size, design size, a, l, name
                let k = usize::from(op - 242);
                let names = usize::from(*dvi.get(at + k + 12)?) + usize::from(*dvi.get(at + k + 13)?);
                k + 14 + names
            }
            247 => 14 + usize::from(*dvi.get(at + 13)?), // pre: i, num, den, mag, k, comment
            248 => return Some(found),                   // post
            _ => return None,
        };
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_package_file_tex_may_not_read_says_to_list_it() {
        let denied = "latex: /home/u/texmf/tex/latex/dep/dep.sty: Permission denied";
        assert!(super::package_hint(denied).contains("packages"));
        assert_eq!(super::package_hint("latex: /etc/hostname: Permission denied"), "");
        assert_eq!(super::package_hint("latex: dep.sty: No such file"), "");
    }

    #[test]
    fn a_font_drawn_blank_or_in_another_font_is_found_on_stderr() {
        let found = super::missing_font_in;
        assert_eq!(
            found("dvipng warning: font bbm10 at 2400 dpi not found, characters will be left blank"),
            Some("bbm10")
        );
        assert_eq!(
            found("dvipng warning: font bbm7 not found, using cmr10 at 600 dpi instead"),
            Some("bbm7")
        );
        assert_eq!(found("dvips: PK font bbm10 not found; using cmr10"), Some("bbm10"));
        assert_eq!(
            found("dvips: Font ccr10 not found; characters will be left blank."),
            Some("ccr10")
        );
        // Another size, scaled: drawn.
        assert_eq!(
            found("dvipng warning: font cmr10 at 2400 dpi not found, using 600 dpi instead"),
            None
        );
        assert_eq!(found("dvips: Font cmr10 at 2400 not found; scaling 600 instead."), None);
        assert_eq!(found("mktexpk: Running mf-nowin -progname=mf ..."), None);
    }

    #[test]
    fn a_check_whose_test_is_deferred_fails() {
        use crate::protocol::ItemResult;
        let failure = super::probe_failure(Ok(ItemResult::deferred("")));
        assert_eq!(failure.as_deref(), Some("deferred, not drawn"));
        let refused = super::probe_failure(Ok(ItemResult::failure("! Undefined control sequence.")));
        assert_eq!(refused.as_deref(), Some("! Undefined control sequence."));
    }

    #[test]
    fn a_run_reads_the_texmf_cnf_of_a_folder_not_the_folder() {
        let root = std::env::temp_dir().join(format!("typeset-reads-test-{}", std::process::id()));
        std::fs::create_dir_all(root.join("web2c")).unwrap();
        std::fs::create_dir_all(root.join("tree")).unwrap();
        std::fs::write(root.join("web2c/texmf.cnf"), "").unwrap();
        let root = root.canonicalize().unwrap();
        // As kpsewhich expands it: TEXMFCNF lists /, /usr/bin and folders
        // that are not there; a tree may start with !! or hold //.
        let expanded = format!(
            "/:/usr/bin:{0}/web2c:/no/such/web2c:{1}:!!{0}//tree:relative:/no/such/tree",
            root.display(),
            super::TREES_MARK
        );
        let reads = super::tex_reads(&expanded);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(reads, [root.join("tree"), root.join("web2c/texmf.cnf")]);
    }

    #[test]
    fn the_specials_of_a_dvi_are_read() {
        let mut dvi = vec![247, 2, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 3, b'a', b'b', b'c'];
        dvi.push(139);
        dvi.extend([0u8; 44]);
        dvi.extend([243, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, b'c', b'm', b'r', b'1']);
        dvi.extend([239, 10]);
        dvi.extend(b"color push");
        dvi.extend([97, 132, 0, 0, 0, 1, 0, 0, 0, 1]);
        dvi.extend([240, 0, 11]);
        dvi.extend(b"PSFile=\"/x\"");
        dvi.extend([140, 248]);
        let found = super::specials(&dvi).unwrap();
        assert_eq!(found, [&b"color push"[..], &b"PSFile=\"/x\""[..]]);
        assert!(!super::loads_a_file(found[0]));
        assert!(super::loads_a_file(found[1]));
        assert_eq!(super::specials(&dvi[..dvi.len() - 1]), None, "no postamble");
    }
    use super::*;
    use crate::protocol::parse_options;

    fn tex_here() -> bool {
        let tools = Tools::find();
        if !(tools.latex && tools.dvipng) {
            eprintln!("note: latex or dvipng not on PATH, TeX test skipped");
            return false;
        }
        true
    }

    fn options() -> Options {
        parse_options(&json!({ "fg": "#000000", "cell": "19x42" }))
    }

    /// The last row with ink at least half opaque, in flat-bottomed glyphs
    /// that sit on the baseline, is the row just above the baseline dvipng
    /// reports, through the preview border and the crop.
    #[test]
    fn the_baseline_is_where_the_glyphs_sit() {
        if !tex_here() {
            return;
        }
        for pt_px in [2.0, 3.4, 4.1] {
            let mut cfg = options();
            cfg.pt_px = pt_px;
            let tex = Tex::new(&cfg, Cell { width: 19, height: 42 }, "#000000");
            for latex in ["HEL", r"\mathrm{T}"] {
                let dir = Workdir::new().unwrap();
                let document = format!(
                    "{}\\setlength\\PreviewBorder{{1pt}}\\begin{{preview}}$\\textstyle {latex}$\\end{{preview}}\n\\end{{document}}\n",
                    tex.preamble(&[])
                );
                tex.latex(&dir, &document, FORMULA_TIMEOUT, None).unwrap();
                let ink = fit::crop_to_ink(&tex.dvipng(&dir, tex.full_dpi().round() as u32).unwrap().ink().unwrap());
                let base_row = ink.height as i64 - ink.depth;
                let w = ink.width as usize;
                let last_solid = (0..ink.height as usize)
                    .rev()
                    .find(|&y| (0..w).any(|x| ink.rgba[(y * w + x) * 4 + 3] >= 128))
                    .unwrap() as i64;
                assert_eq!(last_solid, base_row - 1, "{latex} at {pt_px} px/pt");
            }
        }
    }

    /// The same through dvips and Ghostscript, as tikz-cd diagrams are
    /// drawn: the depth computed from TeX's box puts the baseline where the
    /// glyphs sit.
    #[test]
    fn a_diagram_baseline_is_where_the_glyphs_sit() {
        let tools = Tools::find();
        if !tex_here() || !tools.dvips || !tools.gs {
            eprintln!("note: dvips or gs not on PATH, Ghostscript baseline test skipped");
            return;
        }
        for pt_px in [2.0, 3.4, 4.1] {
            let mut cfg = options();
            cfg.pt_px = pt_px;
            let tex = Tex::new(&cfg, Cell { width: 19, height: 42 }, "#000000");
            let dir = Workdir::new().unwrap();
            let document = format!(
                "{}\\setlength\\PreviewBorder{{1pt}}\\begin{{preview}}\\setbox0\\hbox{{$\\textstyle HEL$}}\\typeout{{TSDIM \\the\\wd0,\\the\\ht0,\\the\\dp0}}\\box0\\end{{preview}}\n\\end{{document}}\n",
                tex.preamble(&[])
            );
            let log = tex.latex(&dir, &document, FORMULA_TIMEOUT, None).unwrap();
            let (_, _, dp) = measured(&log).unwrap();
            let drawn = tex.diagram_page(&dir, tex.full_dpi().round() as u32, dp + 1.0).unwrap();
            let ink = fit::crop_to_ink(&drawn.ink().unwrap());
            let base_row = ink.height as i64 - ink.depth;
            let w = ink.width as usize;
            let last_solid = (0..ink.height as usize)
                .rev()
                .find(|&y| (0..w).any(|x| ink.rgba[(y * w + x) * 4 + 3] >= 128))
                .unwrap() as i64;
            assert_eq!(last_solid, base_row - 1, "at {pt_px} px/pt");
        }
    }

    /// A fresh folder for a test's formats, never the user's cache.
    fn format_folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("typeset-fmt-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// A formula drawn from the format is the one drawn from the whole
    /// preamble: the same picture, size and baseline, or the same error.
    /// The first formula of a request is drawn while the format is made.
    #[test]
    fn a_formula_from_the_format_is_drawn_as_from_the_preamble() {
        if !tex_here() {
            return;
        }
        let tools = Tools::find();
        let cfg = options();
        let cell = Cell { width: 19, height: 42 };
        let folder = format_folder("same");
        let mut whole = Tex::new(&cfg, cell, "#000000");
        whole.format_dir = None;
        let mut fast = Tex::new(&cfg, cell, "#000000");
        fast.format_dir = Some(folder.clone());
        if fast.format_path("").is_none() {
            eprintln!("note: latex.fmt not found, format test skipped");
            return;
        }
        let diagrams = tools.dvips && tools.gs && has_package(&cfg.packages, "tikz-cd");
        if !diagrams {
            eprintln!("note: dvips, gs or tikz-cd missing, the diagram's format test skipped");
        }
        for diagram in [false, true] {
            if diagram && !diagrams {
                continue;
            }
            let head = fast.head(&formula_extra(diagram));
            let path = fast.format_path(&head).expect("latex.fmt found");
            let formulas: &[&str] = if diagram {
                &[r#"\begin{tikzcd} A \arrow[r, "f"] & B \end{tikzcd}"#]
            } else {
                // siunitx, the Unicode table, MIRRORLESS, a CSS colour, CJK,
                // and a font at each size up to 99pt: past latex's font
                // memory (font_mem_size.latex in texmf.cnf), which a run
                // from the format must read as a run without it does.
                &[
                    r"\SI{41}{\metre\per\second}",
                    r"α ≤ \reflectbox{b} \color{crimson}{x} \text{漢}",
                    r"\foo",
                    r"\text{\count1=5 \loop{\fontsize{\the\count1.5}{1}\selectfont x}\advance\count1 by 1 \ifnum\count1<100 \repeat}",
                ]
            };
            if diagram {
                assert!(
                    build_format(&head, &path, PICTURE_TIMEOUT, &fast.reads()),
                    "the format is made"
                );
            } else {
                let first = fast.formula("x^2", false, false);
                assert!(first.is_ok(), "{first:?}");
                fast.wait_for_formats();
            }
            assert!(path.is_file(), "the format is made");
            // With the files it read, those the packages it names load too.
            assert!(sources_unchanged(&path), "its files are listed as they are");
            let sources = std::fs::read_to_string(sources_of(&path)).unwrap();
            assert!(sources.contains("/amsopn.sty\""), "amsmath's own files are listed");
            for latex in formulas {
                let drawn = |tex: &Tex| format!("{:?}", tex.formula(latex, true, diagram));
                assert_eq!(drawn(&fast), drawn(&whole), "{latex}");
            }
            assert_eq!(
                lock(&fast.formats).get(&path),
                Some(&Slot::Ready),
                "the format was used"
            );
        }
        let refused = fast.formula(r"\foo", false, false);
        assert!(
            matches!(&refused, Err(Failure::Refused(error)) if error == r"! Undefined control sequence. \foo"),
            "{refused:?}"
        );
        drop(fast);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// A format that will not load (cut short, or no format at all) is
    /// deleted with its list of files, and the formula is drawn from the
    /// whole preamble.
    #[test]
    fn a_broken_format_is_dropped_and_the_formula_still_drawn() {
        if !tex_here() {
            return;
        }
        let cfg = options();
        for broken in ["cut-short", "not-a-format"] {
            let folder = format_folder(broken);
            let mut tex = Tex::new(&cfg, Cell { width: 19, height: 42 }, "#000000");
            tex.format_dir = Some(folder.clone());
            if tex.format_path("").is_none() {
                eprintln!("note: latex.fmt not found, format test skipped");
                return;
            }
            let head = tex.head(&formula_extra(false));
            let path = tex.format_path(&head).expect("latex.fmt found");
            assert!(
                build_format(&head, &path, PICTURE_TIMEOUT, &tex.reads()),
                "the format is made"
            );
            let bytes = if broken == "cut-short" {
                let whole = std::fs::read(&path).unwrap();
                whole[..whole.len() / 3].to_vec()
            } else {
                b"not a format\n".to_vec()
            };
            std::fs::write(&path, bytes).unwrap();
            let drawn = tex.formula("x^2", false, false);
            assert!(drawn.is_ok(), "{broken}: {drawn:?}");
            assert!(!path.exists(), "{broken}: the format is deleted");
            assert!(!sources_of(&path).exists(), "{broken}: with its list");
            assert_eq!(lock(&tex.formats).get(&path), Some(&Slot::Broken), "{broken}");
            drop(tex);
            std::fs::remove_dir_all(&folder).unwrap();
        }
    }

    /// A format one of whose files has changed since it was made, or that
    /// has no list of them, is not loaded: it is made again.
    #[test]
    fn a_format_whose_files_changed_is_made_again() {
        if !tex_here() {
            return;
        }
        let cfg = options();
        for case in ["changed", "no-list"] {
            let folder = format_folder(case);
            let mut tex = Tex::new(&cfg, Cell { width: 19, height: 42 }, "#000000");
            tex.format_dir = Some(folder.clone());
            if tex.format_path("").is_none() {
                eprintln!("note: latex.fmt not found, format test skipped");
                return;
            }
            let head = tex.head(&formula_extra(false));
            let path = tex.format_path(&head).expect("latex.fmt found");
            assert!(
                build_format(&head, &path, PICTURE_TIMEOUT, &tex.reads()),
                "the format is made"
            );
            let list = sources_of(&path);
            if case == "changed" {
                // As when a file grows by a byte: its size is not the one listed.
                let mut stamps: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&list).unwrap()).unwrap();
                stamps[0][1] = json!(stamps[0][1].as_u64().unwrap() + 1);
                std::fs::write(&list, Value::Array(stamps).to_string()).unwrap();
            } else {
                std::fs::remove_file(&list).unwrap();
            }
            assert!(!sources_unchanged(&path), "{case}");
            let drawn = tex.formula("x^2", false, false);
            assert!(drawn.is_ok(), "{case}: {drawn:?}");
            tex.wait_for_formats();
            assert_eq!(lock(&tex.formats).get(&path), Some(&Slot::Ready), "{case}: made again");
            assert!(sources_unchanged(&path), "{case}: with a list of the files as they are");
            drop(tex);
            std::fs::remove_dir_all(&folder).unwrap();
        }
    }

    /// A kept picture serves every cell size and width: TeX runs once, and
    /// each answer is what a request with no cache gives. One too large
    /// for a narrow reply is drawn in a wide one, whichever comes first.
    /// The ```tikz block is large: rastered whole, it passes the size at
    /// which Ghostscript would draw it in bands through a temporary file.
    #[test]
    fn a_kept_picture_is_fitted_anew_to_each_cell_and_width() {
        if !tex_here() {
            return;
        }
        let folder = format_folder("kept");
        let (large, small) = (Cell { width: 19, height: 42 }, Cell { width: 10, height: 22 });
        let cases = [(large, 255), (large, 120), (small, 255), (small, 120), (large, 2)];
        let reversed: Vec<_> = cases.iter().rev().copied().collect();
        let formula = |latex: &str| Job::Formula {
            latex: latex.into(),
            display: false,
            ratex_error: "RaTeX".into(),
        };
        let mut jobs = vec![
            (formula(r"\SI{1234567}{\metre\per\second}"), &cases[..]),
            (formula(r"\SI{7654321}{\metre\per\second}"), &reversed[..]),
        ];
        let tools = Tools::find();
        if tools.dvips && tools.gs {
            let source = r"\draw[step=1] (0,0) grid (24,18); \draw (12,9) circle (8);";
            jobs.push((Job::Tikz { source: source.into() }, &cases[..]));
        } else {
            eprintln!("note: dvips or gs not on PATH, the kept ```tikz block skipped");
        }
        for (job, order) in jobs {
            let latex = match &job {
                Job::Formula { latex, .. } | Job::Diagram { latex, .. } => latex,
                Job::Tikz { source } => source,
            };
            let mut runs = Vec::new();
            for &(cell, max_columns) in order {
                let mut cfg = options();
                cfg.max_columns = max_columns;
                let answer = |dir: Option<&PathBuf>| {
                    let mut tex = Tex::new(&cfg, cell, "#000000");
                    tex.format_dir = None;
                    tex.cache_dir = dir.cloned();
                    let answer = tex.run_all(std::slice::from_ref(&job));
                    (format!("{answer:?}"), tex.latex_runs.load(Ordering::Relaxed))
                };
                let (kept, ran) = answer(Some(&folder));
                let (fresh, _) = answer(None);
                assert_eq!(kept, fresh, "{latex} at {cell:?}, {max_columns} columns");
                let drawn = kept.contains("Picture");
                assert_eq!(drawn, max_columns > 2, "{latex} at {max_columns} columns: {kept}");
                if !drawn {
                    let refusal = match job {
                        Job::Tikz { .. } => "too large to fit the reply",
                        _ => "RaTeX; TeX: too large",
                    };
                    assert!(kept.contains(refusal), "{kept}");
                }
                runs.push(ran);
            }
            assert_eq!(runs, [1, 0, 0, 0, 0], "{latex}: latex runs per request");
        }
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_tikz_block_takes_libraries_and_some_packages() {
        let user = vec!["tensor".to_string()];
        let parsed = parse_tikz(
            "% a plot\n\\usetikzlibrary{arrows.meta, calc}\n\\usepackage[siunitx]{circuitikz}\n\\draw (0,0) -- (1,1);",
            &user,
        )
        .unwrap();
        assert_eq!(
            parsed.preamble,
            vec![
                r"\usetikzlibrary{arrows.meta, calc}",
                r"\usepackage[siunitx]{circuitikz}"
            ]
        );
        assert_eq!(
            parsed.picture,
            "\\begin{tikzpicture}\n\\draw (0,0) -- (1,1);\n\\end{tikzpicture}"
        );
        let whole = parse_tikz("\\begin{tikzpicture}\\node {a};\\end{tikzpicture}", &user).unwrap();
        assert_eq!(whole.picture, "\\begin{tikzpicture}\\node {a};\\end{tikzpicture}");
        assert!(parse_tikz("\\usepackage{tensor}\n\\draw (0,0);", &user).is_ok());
        let refused = parse_tikz("\\usepackage{shellesc}\n\\draw (0,0);", &user).unwrap_err();
        assert!(refused.contains("shellesc"), "{refused}");
        let late = parse_tikz("\\draw (0,0);\n\\usepackage{pgfplots}", &user).unwrap_err();
        assert!(late.contains("only at the top"), "{late}");
    }

    #[test]
    fn a_pasted_standalone_document_is_unwrapped() {
        let parsed = parse_tikz(
            "\\documentclass[tikz]{standalone}\n\\usepackage{tikz}\n\\begin{document}\n\\begin{tikzpicture}\n\\draw (0,0) circle (1);\n\\end{tikzpicture}\n\\end{document}",
            &[],
        )
        .unwrap();
        assert_eq!(parsed.preamble, vec![r"\usepackage{tikz}"]);
        assert_eq!(
            parsed.picture,
            "\\begin{tikzpicture}\n\\draw (0,0) circle (1);\n\\end{tikzpicture}"
        );
    }

    #[test]
    fn the_unicode_table_pairs_one_character_with_its_tex() {
        let tokens: Vec<&str> = UNICODE_MATH.split_whitespace().collect();
        assert_eq!(tokens.len() % 2, 0);
        for pair in tokens.chunks(2) {
            assert_eq!(pair[0].chars().count(), 1, "{pair:?}");
            assert!(pair[1].is_ascii(), "{pair:?}");
        }
        assert!(unicode_math().contains(r"\DeclareUnicodeCharacter{03B1}{\ensuremath{\alpha}}"));
        assert!(unicode_math().contains(r"\DeclareUnicodeCharacter{0391}{A}"));
    }

    #[test]
    fn errors_name_the_undefined_command() {
        let log = "! Undefined control sequence.\nl.12 $\\textstyle \\foo\n";
        assert_eq!(first_error(log).unwrap(), r"! Undefined control sequence. \foo");
        assert_eq!(
            user_first(r"\newcommand{\abs}[1]{|#1|}\DeclareMathOperator{\Tr}{Tr}"),
            r"\let\abs\relax\let\Tr\relax"
        );
    }
}
