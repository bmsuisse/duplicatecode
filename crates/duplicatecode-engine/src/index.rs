//! Scoring and matching of query units against a corpus.

use crate::similarity::{
    containment_sorted, cosine_normed, dot, inter_count, jaccard, jaccard_sorted, lcs_ratio,
    multiset_dice, weighted_jaccard_sorted,
};
use crate::units::Unit;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Scores {
    /// Jaccard of normalized token 4-grams.
    pub structural: f64,
    /// Jaccard of normalized token 2-grams (tolerates reordering).
    pub loose: f64,
    /// Overlap coefficient of the 4-grams (one unit embedded in a bigger one).
    pub containment: f64,
    /// Cosine of syntax-node-kind histograms.
    pub kinds: f64,
    /// Jaccard of notable literals; 0 when either side has none.
    pub literals: f64,
    /// Jaccard of called and accessed API names.
    pub api: f64,
    /// Jaccard of identifier subwords in the unit names.
    pub name: f64,
    /// Jaccard of called-function names.
    pub callees: f64,
    /// Multiset Dice of normalized statements (order-insensitive).
    pub stmt_exact: f64,
    /// Multiset Dice of coarse statement shapes.
    pub stmt_shape: f64,
    /// Order-aware alignment (LCS) of statement shapes.
    pub stmt_lcs: f64,
    /// Cosine of the whole-unit code embeddings; 0 when either side has none.
    pub embed: f64,
    pub combined: f64,
}

impl Scores {
    /// Feature vector in the order used by [`Weights`].
    pub fn features(&self) -> [f64; N_FEATURES] {
        [
            self.structural,
            self.loose,
            self.kinds,
            self.literals,
            self.api,
            self.name,
            self.callees,
            self.stmt_exact,
            self.stmt_shape,
            self.stmt_lcs,
            self.containment,
            self.embed,
        ]
    }
}

pub const N_FEATURES: usize = 12;
const FEAT_STRUCTURAL: usize = 0;
const FEAT_LOOSE: usize = 1;
const FEAT_KINDS: usize = 2;
const FEAT_LITERALS: usize = 3;
const FEAT_API: usize = 4;
const FEAT_NAME: usize = 5;
const FEAT_CALLEES: usize = 6;
const FEAT_STMT_EXACT: usize = 7;
const FEAT_STMT_SHAPE: usize = 8;
const FEAT_STMT_LCS: usize = 9;
const FEAT_CONTAINMENT: usize = 10;
const FEAT_EMBED: usize = 11;
pub const FEATURE_NAMES: [&str; N_FEATURES] = [
    "structural",
    "loose",
    "kinds",
    "literals",
    "api",
    "name",
    "callees",
    "stmt_exact",
    "stmt_shape",
    "stmt_lcs",
    "containment",
    "embed",
];

/// Linear scoring weights (bias first); fitted by `duplicatecode bench --fit`.
#[derive(Clone, Copy, Debug)]
pub struct Weights {
    pub bias: f64,
    pub w: [f64; N_FEATURES],
    /// Embedding cosine at/below which two names count as unrelated (scaled to 0 at the floor, 1 at 1.0).
    pub name_floor: f64,
    /// Replacement weights for SQL, whose clones are best told apart by loose n-grams, referenced
    /// tables/columns and literals rather than by exact 4-gram structure.
    pub sql: Option<[f64; N_FEATURES]>,
    /// Replacement weights for whole-file units (scripts): their names carry no information.
    pub file: Option<[f64; N_FEATURES]>,
    /// Leave out literals/api/callees when neither side has any and spread their weight over the
    /// rest, so structurally identical code without literals is not penalized.
    pub renormalize: bool,
}

impl Weights {
    /// Give the code-embedding cosine weight `lambda` and scale every other weight by `1 - lambda`
    /// (also in the file/SQL overrides). Units without vectors skip the feature (see `renormalize`).
    pub fn with_embed(&self, lambda: f64) -> Weights {
        let mix = |w: [f64; N_FEATURES]| {
            let mut o = w.map(|x| x * (1.0 - lambda));
            o[FEAT_EMBED] = lambda;
            o
        };
        Weights {
            w: mix(self.w),
            file: self.file.map(mix),
            sql: self.sql.map(mix),
            ..*self
        }
    }

    /// Factor by which the remaining weights are scaled when `skipped` weight is left out.
    pub fn renorm_scale(&self, skipped: f64) -> f64 {
        let total: f64 = self.w.iter().sum();
        if total - skipped > 1e-9 {
            total / (total - skipped)
        } else {
            1.0
        }
    }

    /// The weights to use when comparing units like `u`.
    pub fn for_unit(&self, u: &Unit) -> Weights {
        let over = match (u.lang, u.kind.as_str()) {
            (crate::lang::Lang::Sql, _) => self.sql,
            (_, "file") => self.file,
            _ => None,
        };
        over.map_or(*self, |w| Weights {
            w,
            sql: None,
            file: None,
            ..*self
        })
    }
}

impl Default for Weights {
    /// Re-implementation profile: mostly structure, so renamed rewrites still match.
    fn default() -> Self {
        Weights {
            bias: 0.0,
            w: [
                0.16, 0.03, 0.02, 0.13, 0.23, 0.17, 0.0, 0.0, 0.0, 0.0, 0.26, 0.0,
            ],
            name_floor: 0.5,
            renormalize: true,
            file: Some([
                0.58, 0.14, 0.08, 0.06, 0.0, 0.06, 0.06, 0.02, 0.0, 0.0, 0.0, 0.0,
            ]),
            sql: Some([
                0.0, 0.46, 0.0, 0.17, 0.29, 0.02, 0.06, 0.0, 0.0, 0.0, 0.0, 0.0,
            ]),
        }
    }
}

impl Weights {
    /// Copy-paste profile, chosen on ~190 hand-judged pairs from three real repositories
    /// (AUC 0.80 -> 0.88; better on each repo when fitted on the other two). Name similarity,
    /// identical statements and shared literals separate real copies from convention-driven
    /// look-alikes (CRUD endpoints, thin wrappers) far better than raw token overlap.
    pub fn copies() -> Self {
        Weights {
            bias: 0.0,
            w: [
                0.09, 0.0, 0.0, 0.18, 0.09, 0.36, 0.0, 0.27, 0.0, 0.0, 0.0, 0.0,
            ],
            name_floor: 0.5,
            renormalize: false,
            file: None,
            sql: None,
        }
    }
}

pub fn score(a: &Unit, b: &Unit) -> Scores {
    score_with(a, b, &Weights::default())
}

/// Inverse document frequency of token n-grams over a set of units: n-grams that occur in most
/// units (I/O boilerplate, loop headers) say little about whether two units are clones.
pub struct Idf {
    fp: HashMap<u64, f64>,
    fp2: HashMap<u64, f64>,
}

impl Idf {
    pub fn from_units(units: &[Unit]) -> Idf {
        fn table<'a>(sets: impl Iterator<Item = &'a Vec<u64>>, n: usize) -> HashMap<u64, f64> {
            let mut df: HashMap<u64, u32> = HashMap::new();
            for s in sets {
                for g in s {
                    *df.entry(*g).or_default() += 1;
                }
            }
            df.into_iter()
                .map(|(g, d)| (g, (1.0 + n as f64 / d as f64).ln()))
                .collect()
        }
        let n = units.len().max(1);
        Idf {
            fp: table(units.iter().map(|u| &u.fingerprint), n),
            fp2: table(units.iter().map(|u| &u.fingerprint2), n),
        }
    }
}

/// Lexical subword overlap, or — when both names have embeddings — the better of that and the
/// calibrated embedding cosine (so `pickName` ~ `pickLocalizedLabel` can still register).
fn name_similarity(a: &Unit, b: &Unit, floor: f64) -> f64 {
    let lexical = jaccard(&a.name_parts, &b.name_parts);
    match (&a.name_vec, &b.name_vec) {
        (Some(x), Some(y)) => match dot(x, y) {
            Some(cos) => lexical.max(((cos - floor) / (1.0 - floor)).clamp(0.0, 1.0)),
            None => lexical,
        },
        _ => lexical,
    }
}

pub fn score_with(a: &Unit, b: &Unit, weights: &Weights) -> Scores {
    score_with_idf(a, b, weights, None)
}

/// Every feature computed (what the benchmarks report per signal).
pub fn score_with_idf(a: &Unit, b: &Unit, weights: &Weights, idf: Option<&Idf>) -> Scores {
    score_impl(a, b, weights, idf, false)
}

/// Same `combined` as [`score_with`], but features whose weight is 0 are left at 0 instead of
/// computed: the search path only needs the blended score.
pub fn score_lean(a: &Unit, b: &Unit, weights: &Weights) -> Scores {
    score_impl(a, b, weights, None, true)
}

fn score_impl(a: &Unit, b: &Unit, weights: &Weights, idf: Option<&Idf>, lean: bool) -> Scores {
    let weights = &weights.for_unit(a);
    let need = |feature: usize| !lean || weights.w[feature] > 0.0;
    let idf_weight = |table: fn(&Idf) -> &HashMap<u64, f64>| {
        move |g: &u64| idf.and_then(|i| table(i).get(g)).copied().unwrap_or(1.0)
    };
    let ngram = |x: &[u64], y: &[u64], table: fn(&Idf) -> &HashMap<u64, f64>| match idf {
        Some(_) => weighted_jaccard_sorted(x, y, idf_weight(table)),
        None => jaccard_sorted(x, y),
    };
    // structural and containment both need |A ∩ B| of the same 4-gram sets: count it once
    let shared_fp = (need(FEAT_STRUCTURAL) && need(FEAT_CONTAINMENT))
        .then(|| inter_count(&a.fingerprint, &b.fingerprint));
    let mut s = Scores {
        structural: if need(FEAT_STRUCTURAL) {
            match shared_fp {
                Some(inter) if idf.is_none() => {
                    let union = a.fingerprint.len() + b.fingerprint.len() - inter;
                    if union == 0 {
                        0.0
                    } else {
                        inter as f64 / union as f64
                    }
                }
                _ => ngram(&a.fingerprint, &b.fingerprint, |i| &i.fp),
            }
        } else {
            0.0
        },
        loose: if need(FEAT_LOOSE) {
            ngram(&a.fingerprint2, &b.fingerprint2, |i| &i.fp2)
        } else {
            0.0
        },
        containment: if need(FEAT_CONTAINMENT) {
            let m = a.fingerprint.len().min(b.fingerprint.len());
            match shared_fp {
                Some(inter) if m > 0 => inter as f64 / m as f64,
                Some(_) => 0.0,
                None => containment_sorted(&a.fingerprint, &b.fingerprint),
            }
        } else {
            0.0
        },
        kinds: if need(FEAT_KINDS) {
            cosine_normed(&a.kinds, a.kinds_norm, &b.kinds, b.kinds_norm)
        } else {
            0.0
        },
        literals: if need(FEAT_LITERALS) {
            jaccard_sorted(&a.literals_h, &b.literals_h)
        } else {
            0.0
        },
        api: if need(FEAT_API) {
            jaccard_sorted(&a.api_h, &b.api_h)
        } else {
            0.0
        },
        name: if need(FEAT_NAME) {
            name_similarity(a, b, weights.name_floor)
        } else {
            0.0
        },
        callees: if need(FEAT_CALLEES) {
            jaccard_sorted(&a.callees_h, &b.callees_h)
        } else {
            0.0
        },
        stmt_exact: if need(FEAT_STMT_EXACT) {
            multiset_dice(&a.stmts_exact, &b.stmts_exact)
        } else {
            0.0
        },
        stmt_shape: if need(FEAT_STMT_SHAPE) {
            multiset_dice(&a.stmts_shape, &b.stmts_shape)
        } else {
            0.0
        },
        stmt_lcs: if need(FEAT_STMT_LCS) {
            lcs_ratio(&a.shape_seq, &b.shape_seq)
        } else {
            0.0
        },
        embed: match (&a.vec, &b.vec) {
            (Some(x), Some(y)) if need(FEAT_EMBED) => dot(x, y).unwrap_or(0.0).clamp(0.0, 1.0),
            _ => 0.0,
        },
        combined: 0.0,
    };
    // Features that neither side has (no literals, no calls, no vector) say nothing: leave them
    // out and spread their weight over the features that do apply.
    let mut w = weights.w;
    if weights.renormalize {
        let empty = |x: &std::collections::BTreeSet<String>| x.is_empty();
        for (feature, absent) in [
            (FEAT_LITERALS, empty(&a.literals) && empty(&b.literals)),
            (FEAT_API, empty(&a.api) && empty(&b.api)),
            (FEAT_CALLEES, empty(&a.callees) && empty(&b.callees)),
        ] {
            if absent {
                w[feature] = 0.0;
            }
        }
    }
    // a unit without a vector has no embedding term, whatever the profile does about the others
    if a.vec.is_none() || b.vec.is_none() {
        w[FEAT_EMBED] = 0.0;
    }
    let scale = weights.renorm_scale(weights.w.iter().sum::<f64>() - w.iter().sum::<f64>());
    let sum: f64 = s.features().iter().zip(w).map(|(f, w)| f * w).sum();
    s.combined = weights.bias + scale * sum;
    s
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct UnitRef {
    pub file: String,
    pub name: String,
    pub kind: String,
    pub start_line: u32,
    pub end_line: u32,
}

impl From<&Unit> for UnitRef {
    fn from(u: &Unit) -> Self {
        UnitRef {
            file: u.file.clone(),
            name: u.name.clone(),
            kind: u.kind.clone(),
            start_line: u.start_line,
            end_line: u.end_line,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Match {
    pub query: UnitRef,
    pub candidate: UnitRef,
    pub scores: Scores,
}

#[derive(Clone, Copy, Debug)]
pub struct MatchOptions {
    /// Minimum `combined` score to report.
    pub threshold: f64,
    /// Units with fewer normalized tokens are ignored (getters, one-liners).
    pub min_tokens: usize,
    /// Max matches reported per query unit.
    pub top_n: usize,
    /// Units shorter than this many lines only match when they are near-exact copies with the
    /// same name (tiny wrappers around different endpoints are otherwise the top false alarm).
    pub min_lines: u32,
    /// Minimum name similarity: in real code, look-alikes with unrelated names are almost always
    /// convention-driven boilerplate. Set to 0 to hunt for renamed re-implementations.
    pub min_name: f64,
    /// Ignore test code entirely (as query and candidate).
    pub skip_tests: bool,
    /// Scoring weights (see [`Weights::default`] and [`Weights::copies`]).
    pub weights: Weights,
    /// Ignore constructors, dunder methods and similar boilerplate (as query and as candidate).
    pub skip_boilerplate: bool,
    /// Weight the k-gram overlap by inverse document frequency over the corpus, so n-grams that
    /// occur in most units (I/O boilerplate, loop headers) count for less. Shifts score
    /// calibration, so the tuned thresholds were not fitted with it: opt-in.
    pub use_idf: bool,
}

impl Default for MatchOptions {
    fn default() -> Self {
        MatchOptions {
            threshold: 0.5,
            min_tokens: 8,
            top_n: 3,
            min_lines: 6,
            min_name: 0.3,
            weights: Weights::default(),
            skip_tests: false,
            skip_boilerplate: true,
            use_idf: false,
        }
    }
}

fn same_place(a: &Unit, b: &Unit) -> bool {
    a.file == b.file && a.start_line <= b.end_line && b.start_line <= a.end_line
}

/// Name similarity from which a candidate counts as name-matching (the default `--min-name`).
const NAME_PREFERRED: f64 = 0.3;

/// A searchable set of units with an inverted index over their k-gram fingerprints.
pub struct Corpus {
    units: Vec<Unit>,
    postings: std::collections::HashMap<u64, Vec<u32>>,
    /// name subword -> units (used when a minimum name similarity is required)
    name_postings: std::collections::HashMap<String, Vec<u32>>,
    /// distinct name embeddings with their units (empty unless embeddings are enabled)
    sem_names: Vec<(std::sync::Arc<[f32]>, Vec<u32>)>,
    idf: Idf,
}

impl Corpus {
    pub fn new(units: Vec<Unit>) -> Corpus {
        let mut postings: std::collections::HashMap<u64, Vec<u32>> = Default::default();
        for (i, u) in units.iter().enumerate() {
            for h in &u.fingerprint {
                postings.entry(*h).or_default().push(i as u32);
            }
        }
        let mut name_postings: std::collections::HashMap<String, Vec<u32>> = Default::default();
        for (i, u) in units.iter().enumerate() {
            for part in &u.name_parts {
                name_postings
                    .entry(part.clone())
                    .or_default()
                    .push(i as u32);
            }
        }
        let mut by_name: std::collections::HashMap<&str, (std::sync::Arc<[f32]>, Vec<u32>)> =
            Default::default();
        for (i, u) in units.iter().enumerate() {
            if let Some(v) = &u.name_vec {
                by_name
                    .entry(u.name.as_str())
                    .or_insert_with(|| (v.clone(), vec![]))
                    .1
                    .push(i as u32);
            }
        }
        let sem_names = by_name.into_values().collect();
        let idf = Idf::from_units(&units);
        Corpus {
            units,
            idf,
            postings,
            name_postings,
            sem_names,
        }
    }

    pub fn units(&self) -> &[Unit] {
        &self.units
    }

    /// Units that could still reach `threshold`. With the default weights the score is
    /// `w0 * jaccard + (at most rest)`, so a candidate needs `jaccard >= (threshold - rest) / w0`,
    /// and `jaccard >= s` implies at least `s * |A|` shared k-grams. Exact, not heuristic.
    fn candidates(&self, q: &Unit, opts: &MatchOptions) -> Vec<u32> {
        if opts.min_name > 0.0 {
            // a name similarity > 0 needs a shared subword: far fewer candidates than k-grams
            let mut seen = vec![false; self.units.len()];
            let mut out = Vec::new();
            for part in &q.name_parts {
                for &i in self.name_postings.get(part).into_iter().flatten() {
                    if !seen[i as usize] {
                        seen[i as usize] = true;
                        out.push(i);
                    }
                }
            }
            if let Some(qv) = &q.name_vec {
                // semantically close names that share no subword
                let cutoff = opts.weights.name_floor + 0.1;
                for (v, ids) in &self.sem_names {
                    if v.len() == qv.len()
                        && qv
                            .iter()
                            .zip(v.iter())
                            .map(|(a, b)| (*a as f64) * (*b as f64))
                            .sum::<f64>()
                            >= cutoff
                    {
                        for &i in ids {
                            if !seen[i as usize] {
                                seen[i as usize] = true;
                                out.push(i);
                            }
                        }
                    }
                }
            }
            return out;
        }
        let (threshold, w) = (opts.threshold, &opts.weights.for_unit(q));
        let all_same_family = || {
            (0..self.units.len() as u32)
                .filter(|i| self.units[*i as usize].lang.family() == q.lang.family())
                .collect()
        };
        if w.w[FEAT_STRUCTURAL] <= 0.0 {
            // no exact-4-gram term to bound the score by: every same-family unit is a candidate
            return all_same_family();
        }
        let rest: f64 = w.w[1..].iter().filter(|x| **x > 0.0).sum::<f64>() + w.bias.max(0.0);
        // features absent on both sides are renormalized away, which can raise a score by at most
        // `renorm_scale`; bound with it so the prefilter stays exact. A missing vector always drops
        // the embedding weight.
        let skippable = w.w[FEAT_EMBED]
            + if w.renormalize {
                w.w[FEAT_LITERALS] + w.w[FEAT_API] + w.w[FEAT_CALLEES]
            } else {
                0.0
            };
        let mut min_jaccard =
            ((threshold / w.renorm_scale(skippable) - rest) / w.w[FEAT_STRUCTURAL]).max(0.0);
        if opts.use_idf {
            // an IDF-weighted overlap can exceed the plain one when the shared n-grams are rare,
            // so the exact bound no longer holds: loosen it (heuristic)
            min_jaccard *= 0.6;
        }
        if min_jaccard <= 0.0 {
            // the other features alone can reach the threshold, so a pair sharing no 4-gram at all
            // can still match: the k-gram index cannot prune anything
            return all_same_family();
        }
        let min_shared = ((min_jaccard * q.fingerprint.len() as f64).ceil() as u32).max(1);
        let mut counts: std::collections::HashMap<u32, u32> = Default::default();
        for h in &q.fingerprint {
            for &i in self.postings.get(h).into_iter().flatten() {
                *counts.entry(i).or_insert(0) += 1;
            }
        }
        counts
            .into_iter()
            .filter(|(_, c)| *c >= min_shared)
            .map(|(i, _)| i)
            .collect()
    }

    /// Best-scoring units for `q`, highest `combined` first, restricted to the same language
    /// family and excluding `q`'s own location.
    pub fn best_for(&self, q: &Unit, opts: MatchOptions) -> Vec<(&Unit, Scores)> {
        let mut hits: Vec<(&Unit, Scores)> = self
            .candidates(q, &opts)
            .into_iter()
            .map(|i| &self.units[i as usize])
            .filter(|c| {
                c.token_count() >= opts.min_tokens
                    && !(opts.skip_boilerplate && c.boilerplate)
                    && !(opts.skip_tests && c.is_test)
                    && c.lang.family() == q.lang.family()
                    && !same_place(q, c)
            })
            .map(|c| {
                let idf = opts.use_idf.then_some(&self.idf);
                (c, score_impl(q, c, &opts.weights, idf, true))
            })
            .filter(|(c, s)| {
                s.combined >= opts.threshold
                    && s.name >= opts.min_name
                    // tiny units and module-level values only count as (near-)exact same-name copies
                    && (!(q.lines.min(c.lines) < opts.min_lines
                        || q.token_count().min(c.token_count()) < 20
                        || q.kind == "value"
                        || c.kind == "value")
                        || (s.name >= 0.8 && s.structural >= 0.95))
                    // test code only counts when the body is (nearly) identical
                    && (!(q.is_test || c.is_test) || s.structural >= 0.95)
            })
            .collect();
        // candidates come out of a hash map: break score ties by place so results are stable
        hits.sort_by(|a, b| {
            b.1.combined
                .total_cmp(&a.1.combined)
                .then_with(|| (&a.0.file, a.0.start_line).cmp(&(&b.0.file, b.0.start_line)))
        });
        if opts.min_name < NAME_PREFERRED {
            // name gate off: unrelated-name look-alikes would otherwise push name-matching
            // candidates out of the top N, so also keep the best name-matching ones (the set a
            // gated run would have returned)
            let mut kept = 0;
            let mut rank = 0;
            hits.retain(|h| {
                rank += 1;
                if rank <= opts.top_n {
                    kept += usize::from(h.1.name >= NAME_PREFERRED);
                    return true;
                }
                let keep = h.1.name >= NAME_PREFERRED && kept < opts.top_n;
                kept += usize::from(keep);
                keep
            });
        } else {
            hits.truncate(opts.top_n);
        }
        hits
    }
}

/// For each query unit, the best-scoring corpus units of the same language family.
pub fn find_matches(queries: &[Unit], corpus: &Corpus, opts: MatchOptions) -> Vec<Match> {
    queries
        .iter()
        .filter(|q| {
            q.token_count() >= opts.min_tokens
                && !(opts.skip_boilerplate && q.boilerplate)
                && !(opts.skip_tests && q.is_test)
        })
        .flat_map(|q| {
            corpus
                .best_for(q, opts)
                .into_iter()
                .map(|(c, scores)| Match {
                    query: q.into(),
                    candidate: c.into(),
                    scores,
                })
        })
        .collect()
}

/// Extract units from a single file (language from the extension); empty if unsupported/unreadable.
fn is_generated(path: &std::path::Path) -> bool {
    let p = path.to_string_lossy();
    p.contains(".gen.")
        || p.contains("/generated/")
        || p.contains("/__generated__/")
        || p.ends_with(".d.ts")
        || p.ends_with(".pb.rs")
        || p.ends_with(".generated.rs")
}

pub fn units_from_file(root: &std::path::Path, path: &std::path::Path) -> Vec<Unit> {
    if is_generated(path) {
        return Vec::new();
    }
    let Some(lang) = crate::lang::Lang::from_path(path) else {
        return Vec::new();
    };
    let Ok(source) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let rel = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    crate::units::extract_units(&rel, lang, &source)
}

const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "bin",
    "obj",
    ".vs",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    "build",
    ".codegraph",
    ".claude",
    ".worktrees",
];

/// Cargo's `src/bin/` holds binary crates' sources, unlike the build-output `bin/` of .NET.
fn is_cargo_bin_dir(path: &std::path::Path) -> bool {
    path.file_name().is_some_and(|n| n == "bin")
        && path
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == "src")
}

/// Supported source files below `root`, honouring `.gitignore`/`.ignore`, skipping hidden and
/// vendored directories, and any `excludes` globs (gitignore syntax, e.g. `**/generated/**`).
pub fn walk_files(root: &std::path::Path, excludes: &[String]) -> Vec<std::path::PathBuf> {
    let mut b = ignore::WalkBuilder::new(root);
    b.require_git(false).filter_entry(|e| {
        e.depth() == 0
            || !e
                .file_name()
                .to_str()
                .is_some_and(|n| SKIP_DIRS.contains(&n) && !is_cargo_bin_dir(e.path()))
    });
    if !excludes.is_empty() {
        let mut ob = ignore::overrides::OverrideBuilder::new(root);
        for g in excludes {
            let _ = ob.add(&format!("!{g}"));
        }
        if let Ok(o) = ob.build() {
            b.overrides(o);
        }
    }
    b.build()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(|e| e.into_path())
        .filter(|p| crate::lang::Lang::from_path(p).is_some())
        .collect()
}

/// All units of all supported files below `root`.
pub fn load_units(root: &std::path::Path) -> Vec<Unit> {
    load_units_with(root, &[])
}

pub fn load_units_with(root: &std::path::Path, excludes: &[String]) -> Vec<Unit> {
    use rayon::prelude::*;
    // parsing dominates the load; the indexed collect keeps the file order, so output is stable
    walk_files(root, excludes)
        .par_iter()
        .map(|p| units_from_file(root, p))
        .collect::<Vec<_>>()
        .into_iter()
        .flatten()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{extract_units, Lang};

    fn units(file: &str, src: &str) -> Vec<Unit> {
        extract_units(file, Lang::Python, src)
    }

    #[test]
    fn walk_keeps_cargo_src_bin_but_skips_build_output_bin() {
        let dir = std::env::temp_dir().join(format!("dc_walk_bin_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for f in ["src/bin/tool.rs", "bin/Debug/x.cs", "src/lib.rs"] {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "fn a() {}\n").unwrap();
        }
        let mut files: Vec<_> = walk_files(&dir, &[])
            .iter()
            .map(|p| {
                p.strip_prefix(&dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        files.sort();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(files, ["src/bin/tool.rs", "src/lib.rs"]);
    }

    #[test]
    fn finds_renamed_copy_and_ignores_unrelated() {
        let a = "def total(items):\n    result = 0\n    for item in items:\n        if item > 0:\n            result += item\n    return result\n";
        let b = "def summe(values):\n    acc = 0\n    for v in values:\n        if v > 0:\n            acc += v\n    return acc\n";
        let c =
            "def other(path):\n    with open(path) as fh:\n        return fh.read().splitlines()\n";
        let mut corpus = units("a.py", a);
        corpus.extend(units("c.py", c));
        let corpus = Corpus::new(corpus);
        let q = units("b.py", b);
        let m = find_matches(
            &q,
            &corpus,
            MatchOptions {
                min_tokens: 5,
                min_lines: 0,
                min_name: 0.0,
                ..Default::default()
            },
        );
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].candidate.name, "total");
        assert!(m[0].scores.structural > 0.99);
    }

    #[test]
    fn index_agrees_with_brute_force_for_every_profile_even_without_shared_ngrams() {
        // same name, calls and literals, but no 4-gram in common (the second unit gets a disjoint
        // fingerprint set): only the other features can make this pair match
        let srcs = [
            "def load_settings(path):\n    data = fetch(path, 'cfg')\n    parsed = parse(data, 'cfg')\n    skip(parsed, 'cfg')\n    return parsed\n",
            "def load_settings(path):\n    data = fetch(path, 'cfg')\n    parsed = parse(data, 'cfg')\n    skip(parsed, 'cfg')\n    return parsed\n",
            "def other(x):\n    y = x + 1\n    z = y * 2 + x\n    return z * 2\n",
        ];
        let mut all: Vec<Unit> = srcs
            .iter()
            .enumerate()
            .flat_map(|(i, s)| units(&format!("{i}.py"), s))
            .collect();
        all[1].fingerprint = (1..9u64).map(|i| i << 40).collect();
        assert_eq!(inter_count(&all[0].fingerprint, &all[1].fingerprint), 0);
        let corpus = Corpus::new(all.clone());
        for (name, weights) in [
            ("reimpl", Weights::default()),
            ("copies", Weights::copies()),
            ("reimpl+embed", Weights::default().with_embed(0.35)),
            ("copies+embed", Weights::copies().with_embed(0.35)),
        ] {
            for threshold in [0.1, 0.3, 0.35, 0.6] {
                let opts = MatchOptions {
                    threshold,
                    min_tokens: 3,
                    top_n: 10,
                    min_lines: 0,
                    min_name: 0.0,
                    weights,
                    skip_tests: false,
                    skip_boilerplate: false,
                    use_idf: false,
                };
                for q in &all {
                    let brute = all
                        .iter()
                        .filter(|c| {
                            !same_place(q, c) && score_with(q, c, &weights).combined >= threshold
                        })
                        .count();
                    assert_eq!(
                        corpus.best_for(q, opts).len(),
                        brute,
                        "{name} @ {threshold} for {}",
                        q.name
                    );
                }
            }
        }
    }

    #[test]
    fn lean_scoring_has_the_same_combined_as_full_scoring() {
        let a = units("a.py", "def f(x):\n    y = g(x, 'k')\n    return y + 1\n").remove(0);
        let b = units("b.py", "def f(x):\n    y = h(x, 'k')\n    return y + 2\n").remove(0);
        for w in [
            Weights::default(),
            Weights::copies(),
            Weights::default().with_embed(0.35),
        ] {
            assert_eq!(
                score_lean(&a, &b, &w).combined,
                score_with(&a, &b, &w).combined
            );
        }
    }

    #[test]
    fn with_embed_changes_nothing_for_units_without_vectors() {
        let a = units("a.py", "def f(x):\n    y = x + 1\n    return y\n").remove(0);
        let b = units("b.py", "def g(x):\n    y = x + 1\n    return y\n").remove(0);
        for w in [Weights::default(), Weights::copies()] {
            let plain = score_with(&a, &b, &w).combined;
            let blended = score_with(&a, &b, &w.with_embed(0.35)).combined;
            // the copies weights sum to 0.99, so renormalizing the embedding term away moves the
            // score by well under 1%; for weights summing to 1 it is exact
            assert!((plain - blended).abs() < 0.005, "{plain} vs {blended}");
        }
    }

    #[test]
    fn index_agrees_with_brute_force_above_threshold() {
        let srcs = [
            "def f(x):\n    y = x + 1\n    z = y * 2 + x\n    w = z - y + x * 3\n    return w * 2\n",
            "def g(x):\n    y = x + 1\n    z = y * 2 + x\n    w = z - y + x * 3\n    return w * 3\n",
            "def h(p):\n    out = [i for i in p if i]\n    total = sum(out) + len(out)\n    return total\n",
        ];
        let all: Vec<Unit> = srcs
            .iter()
            .enumerate()
            .flat_map(|(i, s)| units(&format!("{i}.py"), s))
            .collect();
        let corpus = Corpus::new(all.clone());
        let opts = MatchOptions {
            threshold: 0.45,
            min_tokens: 3,
            top_n: 10,
            min_lines: 0,
            min_name: 0.0,
            weights: Weights::default(),
            skip_tests: false,
            skip_boilerplate: false,
            use_idf: false,
        };
        for q in &all {
            let brute = all
                .iter()
                .filter(|c| !same_place(q, c) && score(q, c).combined >= 0.45)
                .count();
            assert_eq!(corpus.best_for(q, opts).len(), brute);
        }
    }
}

/// One whole-file unit per supported file below `root` (for file-level comparisons).
pub fn load_file_units(root: &std::path::Path) -> Vec<Unit> {
    walk_files(root, &[])
        .iter()
        .filter_map(|p| {
            let lang = crate::lang::Lang::from_path(p)?;
            let source = std::fs::read_to_string(p).ok()?;
            let rel = p
                .strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .replace('\\', "/");
            crate::units::extract_file_unit(&rel, lang, &source)
        })
        .collect()
}
