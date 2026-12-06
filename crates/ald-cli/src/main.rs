//! `ala` — the single ALD command-line interface.
//!
//! Single entry point for every ALA operation: `ala run`, `ala run-batch`,
//! `ala analyze select|score`, `ala verify`, `ala manifest`.

use ald_hashing::{canonical_json, hash_canonical};

fn usage() -> ! {
    eprintln!("usage: ala <run|run-batch|analyze|verify|manifest|journal> [args...]");
    eprintln!("  ala run --manifest <path> --cohort <C> --kind <K> --index <N> --evidence-root <dir> [--treatment-batch-version N] [--protocol-version N]");
    eprintln!("        [--training-interactions-per-direction N] [--learning-mode joint|none|receiver-only]");
    eprintln!("        [--drop-probability NUM/DEN] [--active-sender-tokens 8|16|32] [--held-out-types 12,13,14,15]");
    eprintln!("  ala run-batch --manifest <path> --cohort <C> --kind <K> --indices <N|N-M|N,M,...> --evidence-root <dir> [--jobs N] (run flags otherwise as `run`)");
    eprintln!("  ala analyze select|score --dyad <dir>... --cohort <C> --out <path> [--selection <path>] [--coverage F] [--bootstrap-seed S] [--bootstrap-resamples N] [--attempted N] [--jobs N]");
    eprintln!("  ala verify <evidence.sqlite>");
    eprintln!("  ala manifest --protocol-version <1|2>");
    std::process::exit(2);
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

/// Fail closed on malformed numbers: exit 2 naming the flag and the
/// offending value (same UX as `parse_development_options`).
fn bad_number(what: &str, name: &str, value: &str, expected: &str) -> ! {
    eprintln!("ala {what}: invalid value {value:?} for {name}: expected {expected}");
    usage();
}

fn arg_u32_strict(args: &[String], what: &str, name: &str, default: u32) -> u32 {
    match arg(args, name) {
        None => default,
        Some(v) => v
            .parse()
            .unwrap_or_else(|_| bad_number(what, name, &v, "u32")),
    }
}

fn arg_usize_strict(args: &[String], what: &str, name: &str, default: usize) -> usize {
    match arg(args, name) {
        None => default,
        Some(v) => v
            .parse()
            .unwrap_or_else(|_| bad_number(what, name, &v, "usize")),
    }
}

fn arg_f64_strict(args: &[String], what: &str, name: &str, default: f64) -> f64 {
    match arg(args, name) {
        None => default,
        Some(v) => v
            .parse()
            .unwrap_or_else(|_| bad_number(what, name, &v, "f64")),
    }
}
/// Every logical CPU the runtime reports for this process.
/// `available_parallelism` is the portable std query: it respects OS
/// affinity masks and, on Linux, cgroup CPU quotas, so containers and
/// CI runners size themselves without flags. Detection failure (rare,
/// exotic targets only) falls back to serial execution.
fn detected_cpus() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
}

/// Conservative portable default cap on workers. Dyads are I/O-heavy
/// (a SQLite evidence store plus ten artifact files each), so past a
/// host-dependent point filesystem contention eats the CPU gain: on one
/// measured 30-core macOS host, 30 standard dyads took 7.0s at 1 job,
/// 1.6s at 8, and 4.9s at 30. That knee moves with storage and OS, so
/// the cap is a heuristic, never a promise. `--jobs N` always wins.
const DEFAULT_JOB_CAP: usize = 8;

fn default_jobs() -> usize {
    detected_cpus().min(DEFAULT_JOB_CAP)
}

/// Resolve `--jobs`: absent takes the portable default above, `0` means
/// every detected CPU (uncapped), and a positive value is used verbatim
/// on any machine.
fn parse_jobs(args: &[String], what: &str) -> usize {
    match arg(args, "--jobs") {
        None => default_jobs(),
        Some(v) => {
            let n: usize = v
                .parse()
                .unwrap_or_else(|_| bad_number(what, "--jobs", &v, "usize (0 = all CPUs)"));
            if n == 0 {
                detected_cpus()
            } else {
                n
            }
        }
    }
}

/// Map `f` over `items` on `jobs` scoped threads, returning results in
/// input order. Work is claimed through one atomic counter, so a slow
/// item never strands its chunk. Jobs of 1 (or a single item) take the
/// plain serial path. CPU-bound items here are whole dyads, so threads
/// need no runtime and no extra dependency.
fn parallel_map<T, R, F>(items: &[T], jobs: usize, f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    if jobs <= 1 || items.len() <= 1 {
        return items.iter().map(&f).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<R>>> =
        items.iter().map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..jobs.min(items.len()) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= items.len() {
                    break;
                }
                let r = f(&items[i]);
                // INVARIANT: each slot is written by exactly one worker
                // (its index comes from the atomic counter), so the lock
                // is uncontended and cannot be poisoned by a peer write.
                *slots[i].lock().unwrap() = Some(r);
            });
        }
    });
    slots
        .into_iter()
        // INVARIANT: the scope joined every worker, and every index below
        // items.len() was claimed exactly once, so every slot holds Some.
        .map(|m| m.into_inner().unwrap().unwrap())
        .collect()
}

/// One computed role selection: record (before its lock hash), dyad id,
/// role, and selected predictor id.
type SelectUnit = Result<
    (
        serde_json::Map<String, serde_json::Value>,
        String,
        String,
        String,
    ),
    String,
>;

/// One scored dyad: primary, Brier and success contrast vectors in
/// `CONTRAST_IDS` order, and the per-dyad score document.
type ScoreUnit = Result<(f64, Vec<f64>, Vec<f64>, serde_json::Value), String>;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
    }
    match args[0].as_str() {
        "run" => cmd_run(&args[1..]),
        "run-batch" => cmd_run_batch(&args[1..]),
        "analyze" => cmd_analyze(&args[1..]),
        "verify" => cmd_verify(&args[1..]),
        "manifest" => cmd_manifest(&args[1..]),
        "journal" => cmd_journal(&args[1..]),
        _ => usage(),
    }
}

fn inventory() -> Vec<String> {
    // Frozen 32-token inventory (fixedTokenInventory).
    (0..32).map(|i| format!("tok{i:02}")).collect()
}

/// Validate the process environment against the embedder contract:
/// malformed values or direct secret values fail closed here. Any run
/// itself still takes only explicit flags.
fn validate_runtime_env(what: &str) {
    let process_env: std::collections::HashMap<String, String> = std::env::vars().collect();
    let _runtime_env = ald_config::load_runtime_environment(&process_env).unwrap_or_else(|e| {
        eprintln!("ala {what}: invalid runtime environment: {e}");
        std::process::exit(2);
    });
}

/// Build one dyad request from the shared `run`/`run-batch` flags.
fn dyad_request(
    args: &[String],
    what: &str,
    index: u32,
    development: Option<ald_orchestrator::DevelopmentOptions>,
) -> ald_orchestrator::DyadRequest {
    let protocol_version = arg_u32_strict(args, what, "--protocol-version", 2);
    if protocol_version != 1 && protocol_version != 2 {
        eprintln!(
            "ala {what}: invalid value {protocol_version} for --protocol-version: expected 1 or 2"
        );
        usage();
    }
    ald_orchestrator::DyadRequest {
        manifest_path: arg(args, "--manifest").unwrap_or_else(|| usage()),
        cohort: arg(args, "--cohort").unwrap_or_else(|| usage()),
        kind: arg(args, "--kind").unwrap_or_else(|| usage()),
        index,
        evidence_root: arg(args, "--evidence-root").unwrap_or_else(|| usage()),
        treatment_batch_version: arg_u32_strict(args, what, "--treatment-batch-version", 2),
        protocol_version,
        development,
    }
}

fn cmd_run(args: &[String]) {
    const RUN_FLAGS: &[&str] = &[
        "--manifest",
        "--cohort",
        "--kind",
        "--index",
        "--evidence-root",
        "--treatment-batch-version",
        "--protocol-version",
        "--training-interactions-per-direction",
        "--learning-mode",
        "--drop-probability",
        "--active-sender-tokens",
        "--held-out-types",
    ];
    reject_stray_args(args, "run", RUN_FLAGS);
    reject_duplicate_flags(args, "run", RUN_FLAGS);
    validate_runtime_env("run");
    let development = parse_development_options(args, "run");
    let index: u32 = match arg(args, "--index") {
        None => usage(),
        Some(v) => v
            .parse()
            .unwrap_or_else(|_| bad_number("run", "--index", &v, "u32")),
    };
    let req = dyad_request(args, "run", index, development);
    match ald_orchestrator::run_dyad(&req, &inventory()) {
        Ok(receipt) => {
            // INVARIANT: serializing the receipt struct cannot fail
            // (serde_json only errors on maps with non-string keys).
            println!("{}", serde_json::to_string(&receipt).unwrap());
        }
        Err(e) => {
            eprintln!("ala run failed: {e}");
            std::process::exit(1);
        }
    }
}

/// Parse `--indices`: comma list of `N` and inclusive `N-M` ranges.
/// Sorted ascending; empty, malformed, oversized, or duplicate indices
/// exit 2 before any dyad starts, so a bad spec leaves no partial batch.
fn parse_indices(spec: &str) -> Vec<u32> {
    let bad = || -> ! {
        eprintln!(
            "ala run-batch: invalid --indices {spec:?}: expected N, N-M, or a comma list of those (each 0..=9999)"
        );
        usage();
    };
    let mut out: Vec<u32> = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            bad();
        }
        match part.split_once('-') {
            None => out.push(part.parse().unwrap_or_else(|_| bad())),
            Some((a, b)) => {
                let lo: u32 = a.parse().unwrap_or_else(|_| bad());
                let hi: u32 = b.parse().unwrap_or_else(|_| bad());
                if hi < lo {
                    bad();
                }
                out.extend(lo..=hi);
            }
        }
    }
    if out.is_empty() || out.iter().any(|&i| i > 9999) {
        bad();
    }
    out.sort_unstable();
    if out.windows(2).any(|w| w[0] == w[1]) {
        eprintln!("ala run-batch: duplicate index in --indices {spec:?}");
        std::process::exit(2);
    }
    out
}

/// Run a set of fully independent dyads on a thread pool. Each dyad runs
/// the identical `run_dyad` path as `ala run`, so per-dyad artifacts are
/// byte-identical to serial runs; only receipt wall times and root
/// journal interleaving differ. Journal appends are serialized inside
/// the orchestrator, so the hash chain stays valid. Every dyad is
/// attempted; failures are reported per index and summed into exit 1.
fn cmd_run_batch(args: &[String]) {
    const BATCH_FLAGS: &[&str] = &[
        "--manifest",
        "--cohort",
        "--kind",
        "--indices",
        "--evidence-root",
        "--jobs",
        "--treatment-batch-version",
        "--protocol-version",
        "--training-interactions-per-direction",
        "--learning-mode",
        "--drop-probability",
        "--active-sender-tokens",
        "--held-out-types",
    ];
    reject_stray_args(args, "run-batch", BATCH_FLAGS);
    reject_duplicate_flags(args, "run-batch", BATCH_FLAGS);
    validate_runtime_env("run-batch");
    let indices = parse_indices(&arg(args, "--indices").unwrap_or_else(|| usage()));
    let jobs = parse_jobs(args, "run-batch");
    let development = parse_development_options(args, "run-batch");
    let requests: Vec<ald_orchestrator::DyadRequest> = indices
        .iter()
        .map(|&i| dyad_request(args, "run-batch", i, development.clone()))
        .collect();
    let inventory = inventory();
    let results = parallel_map(&requests, jobs, |req| {
        (
            req.index,
            ald_orchestrator::run_dyad(req, &inventory).map_err(|e| e.to_string()),
        )
    });
    let mut failed = 0usize;
    for (index, result) in &results {
        match result {
            Ok(receipt) => {
                // INVARIANT: serializing the receipt struct cannot fail.
                println!("{}", serde_json::to_string(receipt).unwrap());
            }
            Err(e) => {
                eprintln!("ala run-batch: index {index} failed: {e}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        eprintln!(
            "BATCH FAILED: {failed} of {} dyad(s) failed, jobs {jobs}",
            results.len()
        );
        std::process::exit(1);
    }
    println!("BATCH OK: {} dyad(s), jobs {jobs}", results.len());
}

/// Parse the development flags into requested [`ald_orchestrator::DevelopmentOptions`].
/// Returns `None` when no development flag was passed. Malformed values exit
/// 2 with a naming message; nothing falls back to a default silently.
fn parse_development_options(
    args: &[String],
    what: &str,
) -> Option<ald_orchestrator::DevelopmentOptions> {
    let any = [
        "--training-interactions-per-direction",
        "--learning-mode",
        "--drop-probability",
        "--active-sender-tokens",
        "--held-out-types",
    ]
    .iter()
    .any(|f| arg(args, f).is_some());
    if !any {
        return None;
    }
    let bad = |e: ald_orchestrator::OrchestratorError| -> ! {
        eprintln!("ala {what}: {e}");
        std::process::exit(2);
    };
    Some(ald_orchestrator::DevelopmentOptions {
        training_interactions_per_direction: arg(args, "--training-interactions-per-direction")
            .map(|v| ald_orchestrator::parse_training_interactions(&v).unwrap_or_else(|e| bad(e))),
        learning_mode: arg(args, "--learning-mode")
            .map(|v| ald_orchestrator::parse_learning_mode(&v).unwrap_or_else(|e| bad(e))),
        drop_probability: arg(args, "--drop-probability")
            .map(|v| ald_orchestrator::parse_drop_probability(&v).unwrap_or_else(|e| bad(e))),
        active_sender_tokens: arg(args, "--active-sender-tokens")
            .map(|v| ald_orchestrator::parse_active_sender_tokens(&v).unwrap_or_else(|e| bad(e))),
        held_out_types: arg(args, "--held-out-types")
            .map(|v| ald_orchestrator::parse_held_out_types(&v).unwrap_or_else(|e| bad(e))),
    })
}

/// Reject a repeated scalar flag: a second `--drop-probability` (or any
/// other repeated flag) is almost certainly a copy-paste slip, and silently
/// taking the first value would run the wrong ablation with a zero exit code.
fn reject_duplicate_flags(args: &[String], what: &str, flags: &[&str]) {
    let mut seen = std::collections::HashSet::new();
    let mut i = 0;
    while i < args.len() {
        if flags.contains(&args[i].as_str()) {
            if !seen.insert(args[i].clone()) {
                eprintln!("ala {what}: duplicate flag {:?}", args[i]);
                std::process::exit(2);
            }
            i += 2; // flag + value; a missing value surfaces as usage() below
        } else {
            i += 1; // strays are reported by reject_stray_args
        }
    }
}

/// Reject unknown or bare arguments: silently dropping a `--dyad`
/// value would corrupt `n` with a zero exit code.
fn reject_stray_args(args: &[String], what: &str, flags: &[&str]) {
    let mut i = 0;
    while i < args.len() {
        if flags.contains(&args[i].as_str()) {
            i += 2; // flag + value; a missing value surfaces as usage() below
        } else {
            eprintln!("ala {what}: unexpected argument {:?}", args[i]);
            std::process::exit(2);
        }
    }
}

fn cmd_analyze(args: &[String]) {
    if args.is_empty() {
        usage();
    }
    let stage = args[0].clone();
    reject_stray_args(
        &args[1..],
        "analyze",
        &[
            "--dyad",
            "--cohort",
            "--out",
            "--selection",
            "--coverage",
            "--bootstrap-seed",
            "--bootstrap-resamples",
            "--attempted",
            "--jobs",
        ],
    );
    let dyads: Vec<String> = args
        .windows(2)
        .filter(|w| w[0] == "--dyad")
        .map(|w| w[1].clone())
        .collect();
    let cohort = arg(args, "--cohort").unwrap_or_else(|| usage());
    let out = arg(args, "--out").unwrap_or_else(|| usage());
    if dyads.is_empty() {
        eprintln!("ala analyze: at least one --dyad is required");
        std::process::exit(2);
    }
    let jobs = parse_jobs(args, "analyze");
    match stage.as_str() {
        "select" => cmd_select(&dyads, &cohort, &out, jobs),
        "score" => cmd_score(args, &dyads, &cohort, &out, jobs),
        _ => usage(),
    }
}

fn fail(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1);
}

fn read_json(path: &str, what: &str) -> serde_json::Value {
    let text = std::fs::read_to_string(path).unwrap_or_else(|_| {
        fail(&format!("ala analyze: missing {what} at {path}"));
    });
    serde_json::from_str(&text).unwrap_or_else(|e| {
        fail(&format!("ala analyze: invalid {what} at {path}: {e}"));
    })
}

fn refuse_overwrite(out: &str, stage: &str) {
    if std::path::Path::new(out).exists() {
        fail(&format!(
            "ala analyze {stage}: refusing to overwrite existing {out}"
        ));
    }
}

/// Stable dyad identity: the directory's own name, so locks do not depend on
/// the path the caller happened to pass.
fn dyad_id(dir: &str) -> String {
    std::path::Path::new(dir)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_else(|| fail(&format!("ala analyze: unusable --dyad path {dir:?}")))
        .to_string()
}

fn predictor_id_string(id: ald_analysis::PredictorId) -> String {
    serde_json::to_value(id)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| fail("ala analyze: cannot render predictor id"))
}

fn read_role_folds(dir: &str, role: &str) -> ald_analysis::dyad::RoleFolds {
    let path = format!("{dir}/role-folds-{role}.json");
    let v = read_json(&path, &format!("role folds for {role}"));
    let folds: ald_analysis::dyad::RoleFolds = serde_json::from_value(v).unwrap_or_else(|e| {
        fail(&format!("ala analyze: invalid role folds at {path}: {e}"));
    });
    if folds.role != role {
        fail(&format!(
            "ala analyze: {path} carries role {} folds",
            folds.role
        ));
    }
    folds
}

fn read_branch_probabilities(dir: &str, role: &str) -> Vec<ald_analysis::CaseProbabilities> {
    let path = format!("{dir}/branch-probabilities-{role}.json");
    let v = read_json(&path, &format!("branch probabilities for {role}"));
    serde_json::from_value(v).unwrap_or_else(|e| {
        fail(&format!(
            "ala analyze: invalid branch probabilities at {path}: {e}"
        ));
    })
}

/// Validation-fold predictor selection per role: the ordinary predictor with
/// the lowest realized Brier on validation-selection wins (1e-12 tie
/// tolerance, predictor list order), refit on all permitted folds. Each
/// record's hash is printed for lock-in.
fn cmd_select(dyads: &[String], cohort: &str, out: &str, jobs: usize) {
    refuse_overwrite(out, "select");
    let inventory = inventory();
    // Each (dyad, role) selection is independent: compute on the pool,
    // then hash, print LOCK lines, and assemble in input order so the
    // record file and stdout are byte-identical to the serial run.
    let units: Vec<(usize, &str)> = dyads
        .iter()
        .enumerate()
        .flat_map(|(di, _)| ald_analysis::ROLES.iter().map(move |r| (di, *r)))
        .collect();
    let computed: Vec<SelectUnit> = parallel_map(&units, jobs, |&(di, role)| {
        let d = &dyads[di];
        let id = dyad_id(d);
        let folds = read_role_folds(d, role);
        let sel = ald_analysis::select_ordinary_predictor(
            &inventory,
            &folds.training,
            &folds.validation_fit,
            &folds.validation_selection,
        )
        .map_err(|e| format!("ala analyze select: {id}/{role}: {e}"))?;
        let mut briers = serde_json::Map::new();
        for (pid, b) in &sel.validation_brier_by_predictor {
            briers.insert(predictor_id_string(*pid), serde_json::json!(*b));
        }
        let mut record = serde_json::Map::new();
        record.insert("dyad".to_string(), serde_json::json!(id));
        record.insert("role".to_string(), serde_json::json!(role));
        record.insert(
            "selectedPredictorId".to_string(),
            serde_json::json!(predictor_id_string(sel.selected)),
        );
        record.insert(
            "validationBrierByPredictor".to_string(),
            serde_json::Value::Object(briers),
        );
        record.insert(
            "trainingCases".to_string(),
            serde_json::json!(folds.training.len()),
        );
        record.insert(
            "validationFitCases".to_string(),
            serde_json::json!(folds.validation_fit.len()),
        );
        record.insert(
            "validationSelectionCases".to_string(),
            serde_json::json!(folds.validation_selection.len()),
        );
        record.insert("testCases".to_string(), serde_json::json!(folds.test.len()));
        Ok((
            record,
            id,
            role.to_string(),
            predictor_id_string(sel.selected),
        ))
    });
    let mut records = Vec::new();
    for unit in computed {
        let (mut record, id, role, selected) = unit.unwrap_or_else(|e| fail(&e));
        let h = hash_canonical(
            "ala-lv-selection-v1",
            &serde_json::Value::Object(record.clone()),
        )
        .unwrap_or_else(|e| fail(&format!("ala analyze select: hashing failed: {e}")));
        println!("LOCK {id} {role} {selected} {h}");
        record.insert("recordSha256".to_string(), serde_json::json!(h));
        records.push(serde_json::Value::Object(record));
    }
    let doc = serde_json::json!({"stage": "select", "cohort": cohort, "records": records});
    // INVARIANT: serializing a String-keyed JSON value cannot fail.
    std::fs::write(out, serde_json::to_string_pretty(&doc).unwrap())
        .unwrap_or_else(|e| fail(&format!("ala analyze select: cannot write {out}: {e}")));
    println!("SELECT OK: {} record(s) -> {out}", records.len());
}

/// Cohort scoring: per-dyad primaries via `analyze_dyad`, paired-Brier
/// control contrasts, simultaneous bounds, invalidity bounds, fidelity, and
/// the cohort t-interval plus bootstrap sensitivity interval. The locked
/// selection is re-verified role by role: scoring refuses to proceed when the
/// recomputed winner disagrees with the locked record.
#[allow(clippy::too_many_lines)] // straight-line scoring pipeline; splitting would obscure the stage order.
fn cmd_score(args: &[String], dyads: &[String], cohort: &str, out: &str, jobs: usize) {
    // Parse numbers BEFORE the overwrite guard so a malformed flag reports
    // exit 2 even when the out-path already exists.
    let coverage = arg_f64_strict(args, "analyze score", "--coverage", 0.975);
    let resamples = arg_usize_strict(args, "analyze score", "--bootstrap-resamples", 10_000);
    let attempted = arg_usize_strict(args, "analyze score", "--attempted", dyads.len());
    refuse_overwrite(out, "score");
    let selection_path = arg(args, "--selection").unwrap_or_else(|| usage());
    let seed = arg(args, "--bootstrap-seed").unwrap_or_else(|| usage());

    let selection = read_json(&selection_path, "selection");
    if selection.get("stage").and_then(|v| v.as_str()) != Some("select") {
        fail(&format!(
            "ala analyze score: {selection_path} is not a select record"
        ));
    }
    if selection.get("cohort").and_then(|v| v.as_str()) != Some(cohort) {
        fail(&format!(
            "ala analyze score: selection cohort does not match {cohort}"
        ));
    }
    let records = selection
        .get("records")
        .and_then(|v| v.as_array())
        .unwrap_or_else(|| {
            fail(&format!(
                "ala analyze score: {selection_path} has no records"
            ))
        });
    let locked = |dyad: &str, role: &str| -> &serde_json::Value {
        records
            .iter()
            .find(|r| {
                r.get("dyad").and_then(|v| v.as_str()) == Some(dyad)
                    && r.get("role").and_then(|v| v.as_str()) == Some(role)
            })
            .unwrap_or_else(|| {
                fail(&format!(
                    "ala analyze score: no locked selection for {dyad}/{role}"
                ));
            })
    };

    let mut seen_dyads = std::collections::HashSet::new();
    for d in dyads {
        if !seen_dyads.insert(dyad_id(d)) {
            fail(&format!(
                "ala analyze score: duplicate dyad directory name {d}"
            ));
        }
    }

    let inventory = inventory();
    // Per-dyad scoring is independent: compute on the pool, then fold
    // into the cohort aggregates in input order so primaries, contrast
    // vectors, and dyad docs are identical to the serial run.
    let computed: Vec<ScoreUnit> = parallel_map(dyads, jobs, |d| {
        let id = dyad_id(d);
        let folds: Vec<ald_analysis::dyad::RoleFolds> = ald_analysis::ROLES
            .iter()
            .map(|r| read_role_folds(d, r))
            .collect();
        let result = ald_analysis::analyze_dyad(&id, &folds, &inventory)
            .map_err(|e| format!("ala analyze score: {id}: {e}"))?;
        for role_result in &result.roles {
            let rec = locked(&id, &role_result.role);
            let want = rec
                .get("selectedPredictorId")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let got = predictor_id_string(role_result.selected_predictor_id);
            if want != got {
                return Err(format!(
                    "ala analyze score: {id}/{} selection mismatch: locked {want}, recomputed {got}",
                    role_result.role
                ));
            }
        }
        let mut cases = Vec::new();
        let mut native_all = Vec::new();
        let mut replay_all = Vec::new();
        for (role, f) in ald_analysis::ROLES.iter().zip(folds.iter()) {
            let probs = read_branch_probabilities(d, role);
            cases.extend(
                ald_analysis::branch_cases(&id, role, &probs)
                    .map_err(|e| format!("ala analyze score: {id}: {e}"))?,
            );
            for row in &f.test {
                native_all.push(row.native_distribution.clone());
                replay_all.push(row.replay_distribution.clone());
            }
        }
        let brier_contrasts = ald_analysis::brier_control_contrasts(&id, &cases)
            .map_err(|e| format!("ala analyze score: {id}: {e}"))?;
        let success_contrasts = ald_analysis::success_control_contrasts(&id, &cases)
            .map_err(|e| format!("ala analyze score: {id}: {e}"))?;
        let fid = ald_analysis::fidelity(&native_all, &replay_all)
            .map_err(|e| format!("ala analyze score: {id}: {e}"))?;
        for (name, map) in [("Brier", &brier_contrasts), ("success", &success_contrasts)] {
            for k in map.keys() {
                if !ald_analysis::CONTRAST_IDS.contains(&k.as_str()) {
                    return Err(format!(
                        "ala analyze score: {id}: analysis returned unknown {name} contrast {k}"
                    ));
                }
            }
        }
        let mut brier_vec = Vec::with_capacity(ald_analysis::CONTRAST_IDS.len());
        let mut success_vec = Vec::with_capacity(ald_analysis::CONTRAST_IDS.len());
        for cid in ald_analysis::CONTRAST_IDS {
            brier_vec.push(*brier_contrasts.get(cid).ok_or_else(|| {
                format!("ala analyze score: {id}: analysis returned no Brier contrast for {cid}")
            })?);
            success_vec.push(*success_contrasts.get(cid).ok_or_else(|| {
                format!("ala analyze score: {id}: analysis returned no success contrast for {cid}")
            })?);
        }
        Ok((
            result.primary,
            brier_vec,
            success_vec,
            serde_json::json!({
                "dyad": id,
                "primary": result.primary,
                "roles": result.roles,
                "brierContrasts": brier_contrasts,
                "successContrasts": success_contrasts,
                "fidelity": fid,
            }),
        ))
    });

    let mut primaries = Vec::with_capacity(dyads.len());
    let mut per_contrast_brier: std::collections::BTreeMap<String, Vec<f64>> =
        ald_analysis::CONTRAST_IDS
            .iter()
            .map(|c| (c.to_string(), Vec::new()))
            .collect();
    let mut per_contrast_success: std::collections::BTreeMap<String, Vec<f64>> =
        ald_analysis::CONTRAST_IDS
            .iter()
            .map(|c| (c.to_string(), Vec::new()))
            .collect();
    let mut dyad_docs = Vec::with_capacity(dyads.len());
    for unit in computed {
        let (primary, brier_vec, success_vec, doc) = unit.unwrap_or_else(|e| fail(&e));
        primaries.push(primary);
        for (cid, b) in ald_analysis::CONTRAST_IDS.iter().zip(brier_vec.iter()) {
            // INVARIANT: both maps were seeded from CONTRAST_IDS above,
            // so every key exists.
            per_contrast_brier.get_mut(*cid).unwrap().push(*b);
        }
        for (cid, s) in ald_analysis::CONTRAST_IDS.iter().zip(success_vec.iter()) {
            per_contrast_success.get_mut(*cid).unwrap().push(*s);
        }
        dyad_docs.push(doc);
    }

    let iv = ald_analysis::dyad::cohort_interval(cohort, &primaries, coverage)
        .unwrap_or_else(|e| fail(&format!("ala analyze score: interval: {e}")));
    let bs = ald_analysis::bootstrap_mean_ci(&primaries, &seed, resamples, 0.95)
        .unwrap_or_else(|e| fail(&format!("ala analyze score: bootstrap: {e}")));
    let mut bounds = serde_json::Map::new();
    let mut invalid_brier = serde_json::Map::new();
    let mut invalid_success = serde_json::Map::new();
    for cid in ald_analysis::CONTRAST_IDS {
        let vals = &per_contrast_brier[cid];
        let b = ald_analysis::simultaneous_bounds(cid, vals)
            .unwrap_or_else(|e| fail(&format!("ala analyze score: bounds: {e}")));
        // INVARIANT (covers all three to_value calls in this loop):
        // serializing these plain structs cannot fail (serde_json only
        // errors on maps with non-string keys; the analysis errors are
        // already mapped to fail() above).
        bounds.insert(cid.to_string(), serde_json::to_value(&b).unwrap());
        let ib = ald_analysis::invalidity_bounds(vals, attempted, ald_analysis::PRIMARY_ADMISSIBLE)
            .unwrap_or_else(|e| fail(&format!("ala analyze score: invalidity bounds: {e}")));
        invalid_brier.insert(cid.to_string(), serde_json::to_value(&ib).unwrap());
        let is = ald_analysis::invalidity_bounds(
            &per_contrast_success[cid],
            attempted,
            ald_analysis::SUCCESS_CONTRAST_ADMISSIBLE,
        )
        .unwrap_or_else(|e| fail(&format!("ala analyze score: invalidity bounds: {e}")));
        invalid_success.insert(cid.to_string(), serde_json::to_value(&is).unwrap());
    }
    let mut doc = serde_json::Map::new();
    doc.insert("stage".to_string(), serde_json::json!("score"));
    doc.insert("cohort".to_string(), serde_json::json!(cohort));
    doc.insert("selection".to_string(), serde_json::json!(selection_path));
    doc.insert("coverage".to_string(), serde_json::json!(coverage));
    doc.insert("bootstrapSeed".to_string(), serde_json::json!(seed));
    doc.insert(
        "bootstrapResamples".to_string(),
        serde_json::json!(resamples),
    );
    doc.insert("n".to_string(), serde_json::json!(primaries.len()));
    doc.insert("attempted".to_string(), serde_json::json!(attempted));
    doc.insert("dyads".to_string(), serde_json::Value::Array(dyad_docs));
    // INVARIANT: serializing these plain structs cannot fail.
    doc.insert("interval".to_string(), serde_json::to_value(&iv).unwrap());
    doc.insert("bootstrap".to_string(), serde_json::to_value(&bs).unwrap());
    doc.insert(
        "controlBounds".to_string(),
        serde_json::Value::Object(bounds),
    );
    let primary_bounds =
        ald_analysis::invalidity_bounds(&primaries, attempted, ald_analysis::PRIMARY_ADMISSIBLE)
            .unwrap_or_else(|e| {
                fail(&format!(
                    "ala analyze score: primary invalidity bounds: {e}"
                ));
            });
    doc.insert(
        "invalidityBounds".to_string(),
        serde_json::json!({
            "primary": primary_bounds,
            "brierContrasts": invalid_brier,
            "successContrasts": invalid_success,
        }),
    );
    let h = hash_canonical("ala-lv-score-v1", &serde_json::Value::Object(doc.clone()))
        .unwrap_or_else(|e| fail(&format!("ala analyze score: hashing failed: {e}")));
    doc.insert("docSha256".to_string(), serde_json::json!(h));
    // INVARIANT: serializing a String-keyed JSON value cannot fail.
    std::fs::write(out, serde_json::to_string_pretty(&doc).unwrap())
        .unwrap_or_else(|e| fail(&format!("ala analyze score: cannot write {out}: {e}")));
    println!("SCORE OK: n={} -> {out}", primaries.len());
}

fn cmd_verify(args: &[String]) {
    let path = args.first().unwrap_or_else(|| usage());
    let conn = ald_evidence::open(path).unwrap_or_else(|e| {
        eprintln!("ala verify: cannot open {path}: {e}");
        std::process::exit(1);
    });
    match ald_verifier::verify_bundle(&conn) {
        Ok(r) => {
            // INVARIANT: serializing the verify report struct cannot fail.
            println!("{}", serde_json::to_string_pretty(&r).unwrap());
            if !r.ok {
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("ala verify failed: {e}");
            std::process::exit(1);
        }
    }
}

/// Compile-time copy of the frozen protocol files, so `ala manifest`
/// works from any working directory. The live `protocols/` file is
/// preferred when present (see `cmd_manifest`).
fn embedded_manifest(v: u32) -> &'static str {
    match v {
        1 => include_str!("../../../protocols/ala-lv-execution-manifest.v1.json"),
        _ => include_str!("../../../protocols/ala-lv-execution-manifest.v2.json"),
    }
}

fn cmd_manifest(args: &[String]) {
    let v = arg_u32_strict(args, "manifest", "--protocol-version", 2);
    if v != 1 && v != 2 {
        eprintln!("ala manifest: invalid value {v} for --protocol-version: expected 1 or 2");
        usage();
    }
    let rel = format!("protocols/ala-lv-execution-manifest.v{v}.json");
    // Prefer the live file when run from the repo root (corruption on disk
    // must fail); otherwise validate the shipped bytes embedded at build.
    let text = match std::fs::read_to_string(&rel) {
        Ok(t) => t,
        Err(_) => embedded_manifest(v).to_string(),
    };
    let proto: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|e| {
        eprintln!("ala manifest: protocol file {rel} is not valid JSON: {e}");
        std::process::exit(2);
    });
    if proto.get("studyId").and_then(|s| s.as_str()) != Some("ALA-LV") {
        eprintln!("ala manifest: protocol file {rel} is not an ALA-LV manifest");
        std::process::exit(2);
    }
    // manifestVersion names the envelope schema (v1 in both frozen files),
    // not the protocol version; the protocol version is carried by
    // seedPolicy.root. Both files are campaign-frozen (v2 bytes pinned by
    // sha ba6a0d08 and every receipt's manifest_sha256), so the fix is
    // validation here, never byte edits (P2-CLEAN-FORK-04).
    if proto.get("manifestVersion").and_then(|s| s.as_str()) != Some("ala-lv-execution-manifest/v1")
    {
        eprintln!(
            "ala manifest: protocol file {rel} has an unexpected manifestVersion (want ala-lv-execution-manifest/v1)"
        );
        std::process::exit(2);
    }
    let want_root = format!("ala-ledger-value-v{v}");
    if proto.pointer("/seedPolicy/root").and_then(|s| s.as_str()) != Some(want_root.as_str()) {
        eprintln!(
            "ala manifest: protocol file {rel} seedPolicy.root does not match --protocol-version {v} (want {want_root})"
        );
        std::process::exit(2);
    }
    let doc = serde_json::json!({
        "protocolVersion": v,
        "manifest": rel,
    });
    // INVARIANT: serializing a String-keyed JSON value cannot fail; the
    // from_str above parses what to_string just produced.
    let text = serde_json::to_string(&doc).unwrap();
    let canonical =
        canonical_json(&serde_json::from_str::<serde_json::Value>(&text).unwrap()).unwrap();
    println!("{canonical}");
}

fn cmd_journal(args: &[String]) {
    // Append one hash-chained entry to a journal file. The --line body is a
    // JSON object WITHOUT chain fields; seq/previousHash/entryHash are
    // assigned by the verified append, so output is verifiable by the same
    // canonical/hash rules run_dyad uses.
    let path = arg(args, "--journal").unwrap_or_else(|| usage());
    let line = arg(args, "--line").unwrap_or_else(|| usage());
    let body: serde_json::Value = serde_json::from_str(&line).unwrap_or_else(|e| {
        eprintln!("ala journal: --line must be a JSON object: {e}");
        std::process::exit(2);
    });
    let map = body.as_object().unwrap_or_else(|| {
        eprintln!("ala journal: --line must be a JSON object, not an array or scalar");
        std::process::exit(2);
    });
    for f in ["seq", "previousHash", "entryHash"] {
        if map.contains_key(f) {
            eprintln!("ala journal: --line must not carry chain field {f:?} (assigned on append)");
            std::process::exit(2);
        }
    }
    match ald_orchestrator::journal_append_entry(&path, map.clone()) {
        Ok(hash) => println!("{hash}"),
        Err(e) => {
            eprintln!("ala journal: cannot append to {path}: {e}");
            std::process::exit(1);
        }
    }
}
