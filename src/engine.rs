use crate::ai::AiAction;
use crate::ai_decider::{Candidate, decide_best};
use crate::embedding::embed_text;
use crate::indexer::{downloads_dir, pictures_dirs};
use crate::shell::open_path;
use crate::similarity::cosine_similarity;
use crate::types::SearchResults;
use crate::vector_db::VectorDB;

use chrono::{Duration, Local};
use std::fs;
use std::path::{Path, PathBuf};

pub fn execute_action(action: AiAction, db_path: &Path) -> anyhow::Result<Option<SearchResults>> {
    match action.intent.as_str() {
        "search" | "find" => {
            let res = execute_search(action, db_path)?;
            Ok(Some(res))
        }
        "open" => {
            // The natural end of a search: run the same search, then open the
            // top result. execute_search already puts the AI-confirmed pick
            // first when there is one.
            let res = execute_search(action, db_path)?;

            if let Some(best) = res.items.first() {
                open_path(best)?;
                println!("\nOpened: {best}");
            }

            Ok(Some(res))
        }
        "delete" => {
            // The intent is gone from the prompt, but llama3 is unconstrained
            // and still emits it now and then. Answer it explicitly rather
            // than letting a destructive request look like a parse failure.
            println!("purrl finds files. It never deletes them.");
            Ok(None)
        }
        other => {
            println!("purrl can't do '{other}'. Try `ai find <something>`, then `open <n>`.");
            Ok(None)
        }
    }
}

fn execute_search(action: AiAction, db_path: &Path) -> anyhow::Result<SearchResults> {
    println!("Executing AI search...");

    // ---- Guard: query must exist ----
    let raw_query = match &action.query {
        Some(q) if !q.trim().is_empty() => q.as_str(),
        _ => {
            println!("Cannot search without a query.");
            return Ok(SearchResults { items: vec![] });
        }
    };

    // Cleaned query for embeddings
    let cleaned = clean_query(raw_query);
    let final_query = if cleaned.trim().is_empty() {
        raw_query.to_string()
    } else {
        cleaned
    };

    // ---- Folder resolution ----
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let scope = resolve_scope(&action.folder_hint, &action.query, &home);
    match &scope {
        Some(roots) => {
            let names: Vec<String> = roots.iter().map(|r| r.display().to_string()).collect();
            println!("Searching in: {}", names.join(", "));
        }
        None => println!("Searching everything in the index"),
    }

    // ---- Load embeddings ----
    let db = VectorDB::new(db_path)?;

    println!("Generating query embedding...");
    let query_vec = embed_text(&final_query)?;

    println!("Loading file embeddings...");
    let mut vectors = db.load_all()?;
    println!("Loaded {} vectors from DB", vectors.len());

    vectors.retain(|(path, _)| {
        let path = Path::new(path);
        // A file deleted since the last `index` still has a row. Do not offer it.
        in_scope(path, &scope)
            && path.exists()
            && action
                .time_filter
                .as_ref()
                .is_none_or(|time| file_matches_time(path, time))
    });

    // ---- Score (semantic only) ----
    let scored = score_and_rank(&query_vec, vectors);

    if scored.is_empty() {
        println!("No matches found.");
        return Ok(SearchResults { items: vec![] });
    }

    // ---- Build candidates (max 10) ----
    let top = scored.into_iter().take(10).collect::<Vec<_>>();

    let candidates: Vec<Candidate> = top
        .iter()
        .enumerate()
        .map(|(i, (path, score))| make_candidate(i + 1, path, *score))
        .collect();

    // ---- Decide if second AI should be used ----
    let mut sure_pick: Option<usize> = None;

    if candidates.len() >= 2 {
        let best = candidates[0].score;
        let second = candidates[1].score;

        if is_ambiguous(best, second) {
            sure_pick = match decide_best(raw_query, &candidates) {
                Ok(pick) => pick,
                Err(e) => {
                    // The second opinion is optional, so a failure here is not
                    // fatal -- but it should not be invisible either.
                    println!("(tie-breaker unavailable: {e})");
                    None
                }
            };
        }
    }

    // ---- Output & result ordering ----
    println!("\nResults:");
    let ordered = order_results(&candidates, sure_pick);
    for (i, c) in ordered.iter().enumerate() {
        // The printed number is what `open <n>` takes, so it has to follow the
        // order of the list and not the candidate's original rank.
        let note = if sure_pick == Some(c.idx) {
            "  (picked by the tie-breaker)"
        } else {
            ""
        };
        println!("[{}] {:.4} → {}{note}", i + 1, c.score, c.path);
    }

    Ok(SearchResults {
        items: ordered.iter().map(|c| c.path.clone()).collect(),
    })
}

/// The tie-breaker's pick first, when there is one, then everything else in
/// score order.
fn order_results(candidates: &[Candidate], sure_pick: Option<usize>) -> Vec<&Candidate> {
    let (mut ordered, rest): (Vec<_>, Vec<_>) =
        candidates.iter().partition(|c| sure_pick == Some(c.idx));
    ordered.extend(rest);
    ordered
}

/// Cosine similarity against every stored vector, NaN coerced to zero, best
/// first. Lifted out of execute_search so it can be tested; the arithmetic is
/// unchanged.
fn score_and_rank(query_vec: &[f32], vectors: Vec<(String, Vec<f32>)>) -> Vec<(String, f32)> {
    let mut scored: Vec<(String, f32)> = vectors
        .into_iter()
        .map(|(path, vec)| {
            let s = cosine_similarity(query_vec, &vec);
            (path, if s.is_nan() { 0.0 } else { s })
        })
        .collect();

    scored.sort_by(|a, b| b.1.total_cmp(&a.1));

    scored
}

/// Whether the top two hits are close enough to be worth a second opinion from
/// the decider model. Lifted out of execute_search; thresholds unchanged.
fn is_ambiguous(best: f32, second: f32) -> bool {
    best < 0.75 && (best - second) < 0.08
}

/// Split a scored path into the fields the decider prompt shows.
fn make_candidate(idx: usize, path: &str, score: f32) -> Candidate {
    let p = Path::new(path);

    Candidate {
        idx,
        path: path.to_string(),
        file_name: p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(path)
            .to_string(),
        ext: p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase(),
        folder: p
            .parent()
            .and_then(|pp| pp.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string(),
        score,
    }
}

fn clean_query(q: &str) -> String {
    let stopwords = [
        "find",
        "the",
        "file",
        "that",
        "i",
        "downloaded",
        "download",
        "yesterday",
        "today",
        "please",
        "can",
        "you",
        "my",
        "a",
        "an",
        "is",
        "was",
        "me",
    ];

    q.split_whitespace()
        .filter(|w| !stopwords.contains(&w.to_lowercase().as_str()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Which folders a search is limited to, or None for the whole index.
///
/// Only the indexed folders can be named here. Anything else, including a hint
/// for a folder purrl never indexed, searches everything: narrowing to a folder
/// with no rows in it could only ever answer "No matches found".
fn resolve_scope(
    hint: &Option<String>,
    query: &Option<String>,
    home: &Path,
) -> Option<Vec<PathBuf>> {
    if let Some(h) = hint {
        return match h.to_lowercase().as_str() {
            "downloads" => Some(vec![downloads_dir(home)]),
            "pictures" => Some(pictures_dirs(home)),
            _ => None,
        };
    }

    // "the iso I downloaded" names a folder. "logo image" does not: images are
    // as likely to be in Downloads, so words like photo and image do not narrow.
    let q = query.as_ref()?.to_lowercase();
    q.contains("download").then(|| vec![downloads_dir(home)])
}

fn in_scope(path: &Path, scope: &Option<Vec<PathBuf>>) -> bool {
    match scope {
        Some(roots) => roots.iter().any(|root| path.starts_with(root)),
        None => true,
    }
}

fn file_matches_time(path: &Path, filter: &str) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };

    let modified_dt = chrono::DateTime::<Local>::from(modified);
    let now = Local::now();

    match filter {
        "yesterday" => {
            let y = now - Duration::days(1);
            modified_dt.date_naive() == y.date_naive()
        }
        "today" => modified_dt.date_naive() == now.date_naive(),
        _ => true,
    }
}

// These cover the pure ranking logic only. Nothing here talks to Ollama:
// embed_text, interpret_command and decide_best are never called, which is why
// cargo test passes with no server running.
#[cfg(test)]
mod tests {
    use super::*;

    const EPS: f32 = 1e-6;

    fn v(path: &str, vec: &[f32]) -> (String, Vec<f32>) {
        (path.to_string(), vec.to_vec())
    }

    // ---- score_and_rank ----

    #[test]
    fn ranks_best_match_first() {
        let query = [1.0, 0.0];
        let vectors = vec![
            v("orthogonal", &[0.0, 1.0]),
            v("exact", &[1.0, 0.0]),
            v("diagonal", &[1.0, 1.0]),
        ];

        let ranked = score_and_rank(&query, vectors);

        let names: Vec<&str> = ranked.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(names, vec!["exact", "diagonal", "orthogonal"]);

        assert!((ranked[0].1 - 1.0).abs() < EPS);
        assert!((ranked[1].1 - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-4);
        assert!(ranked[2].1.abs() < EPS);
    }

    #[test]
    fn scores_are_descending() {
        let query = [1.0, 1.0, 1.0];
        let vectors = vec![
            v("a", &[1.0, 0.0, 0.0]),
            v("b", &[1.0, 1.0, 1.0]),
            v("c", &[0.0, 0.0, 1.0]),
            v("d", &[1.0, 1.0, 0.0]),
        ];

        let ranked = score_and_rank(&query, vectors);

        for pair in ranked.windows(2) {
            assert!(
                pair[0].1 >= pair[1].1,
                "not descending: {:?} then {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn nan_scores_become_zero() {
        let query = [1.0, 0.0];
        let vectors = vec![v("poisoned", &[f32::NAN, 1.0]), v("opposed", &[-1.0, 0.0])];

        let ranked = score_and_rank(&query, vectors);

        // The NaN is coerced to 0.0, which also means it outranks a genuinely
        // opposed vector scoring -1.0. Documented, not endorsed.
        assert_eq!(ranked[0].0, "poisoned");
        assert!(ranked[0].1.abs() < EPS);
        assert!(!ranked[0].1.is_nan());
        assert!((ranked[1].1 + 1.0).abs() < EPS);
    }

    #[test]
    fn zero_vectors_score_zero_rather_than_erroring() {
        let query = [0.0, 0.0];
        let vectors = vec![v("anything", &[1.0, 2.0])];

        let ranked = score_and_rank(&query, vectors);

        assert_eq!(ranked.len(), 1);
        assert!(ranked[0].1.abs() < EPS);
    }

    #[test]
    fn empty_input_ranks_to_nothing() {
        assert!(score_and_rank(&[1.0, 0.0], vec![]).is_empty());
    }

    #[test]
    fn every_vector_is_scored_and_kept() {
        // score_and_rank does not truncate; execute_search takes the top 10.
        let query = [1.0, 0.0];
        let vectors: Vec<(String, Vec<f32>)> = (0..25)
            .map(|i| v(&format!("f{i}"), &[1.0, i as f32]))
            .collect();

        assert_eq!(score_and_rank(&query, vectors).len(), 25);
    }

    #[test]
    fn equal_scores_keep_their_original_order() {
        let query = [1.0, 0.0];
        let vectors = vec![
            v("first", &[1.0, 0.0]),
            v("second", &[2.0, 0.0]),
            v("third", &[3.0, 0.0]),
        ];

        // All three are collinear with the query, so all score 1.0 and the
        // stable sort must leave them alone.
        let ranked = score_and_rank(&query, vectors);
        let names: Vec<&str> = ranked.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(names, vec!["first", "second", "third"]);
    }

    // ---- is_ambiguous: the gate on the second AI call ----

    #[test]
    fn close_and_uncertain_results_are_ambiguous() {
        assert!(is_ambiguous(0.70, 0.65));
        assert!(is_ambiguous(0.40, 0.40));
    }

    #[test]
    fn a_confident_top_score_is_never_ambiguous() {
        // Above the 0.75 confidence floor, closeness stops mattering.
        assert!(!is_ambiguous(0.90, 0.899));
        assert!(!is_ambiguous(0.75, 0.75));
    }

    #[test]
    fn a_clear_winner_is_never_ambiguous() {
        // Below the confidence floor, but with a comfortable gap.
        assert!(!is_ambiguous(0.70, 0.60));
        assert!(!is_ambiguous(0.70, 0.10));
    }

    #[test]
    fn ambiguity_boundaries_are_exclusive() {
        // best < 0.75, strictly.
        assert!(is_ambiguous(0.749, 0.749));
        assert!(!is_ambiguous(0.750, 0.750));

        // gap < 0.08, strictly -- but in f32 the boundary does not sit where
        // decimal arithmetic suggests. 0.70 - 0.62 computes to 0.079999976,
        // just under the threshold, so that pair is ambiguous despite looking
        // like an exact 0.08 gap. Pinned because it is exactly the sort of
        // edge a later refactor would move without noticing.
        let best = 0.70_f32;
        let second = 0.62_f32;
        assert!(best - second < 0.08, "gap is {}", best - second);
        assert!(is_ambiguous(best, second));

        // Clear of the threshold in either direction.
        assert!(!is_ambiguous(0.70, 0.61));
        assert!(is_ambiguous(0.70, 0.63));
    }

    // ---- make_candidate ----

    #[test]
    fn candidate_splits_a_path_into_name_ext_and_folder() {
        let c = make_candidate(3, "/home/ada/Downloads/hostel_fees.pdf", 0.42);

        assert_eq!(c.idx, 3);
        assert_eq!(c.path, "/home/ada/Downloads/hostel_fees.pdf");
        assert_eq!(c.file_name, "hostel_fees.pdf");
        assert_eq!(c.ext, "pdf");
        assert_eq!(c.folder, "Downloads");
        assert!((c.score - 0.42).abs() < EPS);
    }

    #[test]
    fn candidate_lowercases_the_extension() {
        let c = make_candidate(1, "/home/ada/Pictures/LOGO.PNG", 1.0);
        assert_eq!(c.ext, "png");
        assert_eq!(c.file_name, "LOGO.PNG");
    }

    #[test]
    fn candidate_handles_a_missing_extension() {
        let c = make_candidate(1, "/home/ada/Downloads/Makefile", 1.0);
        assert_eq!(c.ext, "");
        assert_eq!(c.file_name, "Makefile");
    }

    #[test]
    fn candidate_takes_the_last_extension_only() {
        let c = make_candidate(1, "/home/ada/archive.tar.gz", 1.0);
        assert_eq!(c.ext, "gz");
        assert_eq!(c.file_name, "archive.tar.gz");
    }

    #[test]
    fn candidate_with_no_parent_folder_reports_an_empty_folder() {
        let c = make_candidate(1, "loose_file.txt", 1.0);
        assert_eq!(c.file_name, "loose_file.txt");
        assert_eq!(c.folder, "");
    }

    // ---- clean_query ----

    #[test]
    fn clean_query_drops_stopwords() {
        assert_eq!(clean_query("find the file that i downloaded"), "");
        assert_eq!(clean_query("find my ubuntu iso"), "ubuntu iso");
    }

    #[test]
    fn clean_query_is_case_insensitive() {
        assert_eq!(clean_query("Find The Logo"), "Logo");
    }

    #[test]
    fn clean_query_can_strip_everything() {
        // Which is why execute_search falls back to the raw query when the
        // cleaned one comes back empty.
        assert!(
            clean_query("can you find me the file please")
                .trim()
                .is_empty()
        );
    }

    #[test]
    fn clean_query_keeps_unknown_words_untouched() {
        assert_eq!(
            clean_query("qrcode screenshot 2025"),
            "qrcode screenshot 2025"
        );
    }

    // ---- resolve_scope ----

    const HOME: &str = "/home/ada";

    fn scope(hint: Option<&str>, query: Option<&str>) -> Option<Vec<PathBuf>> {
        resolve_scope(
            &hint.map(String::from),
            &query.map(String::from),
            Path::new(HOME),
        )
    }

    #[test]
    fn a_query_with_no_folder_in_it_searches_the_whole_index() {
        // This used to resolve to the working directory, so "hostel fees" said
        // "No matches found" unless purrl was started in an empty folder.
        assert_eq!(scope(None, Some("hostel fees")), None);
        assert_eq!(scope(None, Some("my logo image")), None);
        assert_eq!(scope(None, None), None);
    }

    #[test]
    fn a_folder_purrl_never_indexes_does_not_narrow_the_search() {
        assert_eq!(scope(Some("documents"), None), None);
    }

    #[test]
    fn explicit_hints_narrow_to_indexed_folders() {
        let home = Path::new(HOME);
        assert_eq!(
            scope(Some("Downloads"), None),
            Some(vec![home.join("Downloads")])
        );
        // The same folders the indexer walks, or the scope would match nothing.
        assert_eq!(scope(Some("pictures"), None), Some(pictures_dirs(home)));
    }

    #[test]
    fn a_hint_beats_the_query_text() {
        assert_eq!(
            scope(Some("pictures"), Some("the one I downloaded")),
            Some(pictures_dirs(Path::new(HOME)))
        );
    }

    #[test]
    fn saying_downloaded_means_the_downloads_folder() {
        assert_eq!(
            scope(None, Some("the iso I downloaded")),
            Some(vec![Path::new(HOME).join("Downloads")])
        );
    }

    #[test]
    fn scope_covers_nested_files_and_not_lookalike_folders() {
        let s = scope(Some("downloads"), None);
        let home = Path::new(HOME);
        assert!(in_scope(&home.join("Downloads/college/a.pdf"), &s));
        assert!(!in_scope(&home.join("Downloads-old/a.pdf"), &s));
        assert!(!in_scope(&home.join("Pictures/a.png"), &s));
        assert!(in_scope(&home.join("Pictures/a.png"), &None));
    }

    // ---- order_results: what `open <n>` opens ----

    fn paths(sure_pick: Option<usize>) -> Vec<String> {
        let candidates: Vec<Candidate> = ["/a", "/b", "/c"]
            .iter()
            .enumerate()
            .map(|(i, p)| make_candidate(i + 1, p, 0.5))
            .collect();
        order_results(&candidates, sure_pick)
            .iter()
            .map(|c| c.path.clone())
            .collect()
    }

    #[test]
    fn a_confirmed_pick_moves_to_the_top_once() {
        assert_eq!(paths(Some(3)), ["/c", "/a", "/b"]);
        assert_eq!(paths(None), ["/a", "/b", "/c"]);
    }
}
