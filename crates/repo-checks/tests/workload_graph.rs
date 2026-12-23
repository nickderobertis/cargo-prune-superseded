//! The real Nx task graphs keep release workloads out of every ordinary gate selection, and
//! every budget this CI measures leaves a saved report that `budget-results` collects.
#![cfg(unix)]

use serde_json::Value;
use serde_norway::Value as Yaml;
use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn tasks(workspace: &Path, args: &[&str]) -> Vec<String> {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("graph.json");
    let output = Command::new(root().join("node_modules/.bin/nx"))
        .current_dir(workspace)
        .env("NX_DAEMON", "false")
        .args(args)
        .arg(format!("--graph={}", path.display()))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let graph: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    graph["tasks"]["tasks"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect()
}

/// A scratch copy of the tracked and unignored tree, its own git repository, with this
/// checkout's `node_modules` linked in.
fn copy_tree() -> tempfile::TempDir {
    let scratch = tempfile::tempdir().unwrap();
    let files = Command::new("git")
        .current_dir(root())
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .output()
        .unwrap();
    assert!(files.status.success());
    for relative in files
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        let relative = std::str::from_utf8(relative).unwrap();
        let destination = scratch.path().join(relative);
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        std::fs::copy(root().join(relative), destination).unwrap();
    }
    std::os::unix::fs::symlink(
        root().join("node_modules"),
        scratch.path().join("node_modules"),
    )
    .unwrap();
    git(scratch.path(), &["init", "--quiet"]);
    git(scratch.path(), &["config", "user.name", "Graph fixture"]);
    git(
        scratch.path(),
        &["config", "user.email", "graph-fixture@example.invalid"],
    );
    git(scratch.path(), &["add", "-A"]);
    scratch
}

fn fixture() -> (tempfile::TempDir, String, String, String) {
    let scratch = copy_tree();
    git(
        scratch.path(),
        &["commit", "--quiet", "-m", "chore: graph fixture baseline"],
    );
    let base = git(scratch.path(), &["rev-parse", "HEAD"]);
    let source = scratch
        .path()
        .join("crates/cargo-prune-superseded/src/lib.rs");
    std::fs::write(
        &source,
        std::fs::read_to_string(&source).unwrap() + "\n// Source-only graph fixture change.\n",
    )
    .unwrap();
    git(scratch.path(), &["add", "-A"]);
    git(
        scratch.path(),
        &["commit", "--quiet", "-m", "chore: change pruning source"],
    );
    let source_head = git(scratch.path(), &["rev-parse", "HEAD"]);
    let journey = scratch
        .path()
        .join("crates/cargo-prune-superseded/tests/workload/tests/journeys.rs");
    std::fs::write(
        &journey,
        std::fs::read_to_string(&journey).unwrap() + "\n// Workload-only graph fixture change.\n",
    )
    .unwrap();
    git(scratch.path(), &["add", "-A"]);
    git(
        scratch.path(),
        &["commit", "--quiet", "-m", "chore: change workload journey"],
    );
    let journey_head = git(scratch.path(), &["rev-parse", "HEAD"]);
    (scratch, base, source_head, journey_head)
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(path)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn release_workload_has_its_own_edge_and_is_absent_from_gate_graphs() {
    let (scratch, base, source_head, journey_head) = fixture();
    let source_base_arg = format!("--base={base}");
    let source_head_arg = format!("--head={source_head}");
    let journey_base_arg = format!("--base={source_head}");
    let journey_head_arg = format!("--head={journey_head}");
    let targets = "format-check,lint,typecheck,test,build,budgets,coverage";
    for args in [
        vec!["run-many", "-t", targets],
        vec![
            "affected",
            &source_base_arg,
            &source_head_arg,
            "-t",
            targets,
        ],
        vec![
            "affected",
            &journey_base_arg,
            &journey_head_arg,
            "-t",
            targets,
        ],
    ] {
        let graph = tasks(scratch.path(), &args);
        assert!(
            !graph.iter().any(|task| task.ends_with(":workload")),
            "unexpected workload in {graph:?}"
        );
    }
    assert_eq!(
        tasks(scratch.path(), &["run-many", "-t", "workload"]),
        ["cargo-prune-superseded-workload:workload"]
    );
    let workflow = std::fs::read_to_string(root().join(".github/workflows/ci.yml")).unwrap();
    assert!(workflow.contains("      - run: just check all\n      - run: just workload"));
    let recipe = std::fs::read_to_string(root().join("justfile")).unwrap();
    assert!(recipe.contains("workload:\n    bunx nx run-many -t workload"));
}

/// Where one budgets file's budgets are measured in CI, or why they are not.
enum Coverage {
    /// `command`, a step of `job` in ci.yml, runs Nx target `target` (`project:target`),
    /// whose `onebudgetspec check` of this file saves `report`; `job` uploads it.
    Measured {
        job: &'static str,
        command: &'static str,
        target: &'static str,
        report: &'static str,
    },
    NotMeasured {
        reason: &'static str,
    },
}

struct Entry {
    file: &'static str,
    budgets: &'static [&'static str],
    coverage: Coverage,
}

/// One entry for every budgets file in the repository, reconciled against the budgets
/// files, the workflows and the Nx targets by `audit`.
const MEASUREMENTS: &[Entry] = &[Entry {
    file: "crates/cargo-prune-superseded/tests/workload/budgets.yaml",
    budgets: &["prune-superseded-pass-seconds"],
    coverage: Coverage::Measured {
        job: "check-all",
        command: "just workload",
        target: "cargo-prune-superseded-workload:workload",
        report: "dist/budget-reports/prune-workload.json",
    },
}];

/// The collector's action, and the artifact names a measuring job uploads under.
const COLLECTOR_ACTION: &str = "nickderobertis/onebudgetspec-github-action@v0.5.0";
const ARTIFACT_PREFIX: &str = "budget-check-results-";

/// Directory names the action never reads production budgets from.
const NOT_PRODUCTION: &[&str] = &[
    "fixture",
    "fixtures",
    "__fixtures__",
    "testdata",
    "conformance",
];

fn read_yaml(workspace: &Path, relative: &str) -> Yaml {
    serde_norway::from_str(&std::fs::read_to_string(workspace.join(relative)).unwrap())
        .unwrap_or_else(|error| panic!("{relative} must be valid YAML: {error}"))
}

/// Every production budgets file git sees in `workspace`, tracked or not yet added.
fn budgets_files(workspace: &Path) -> Vec<String> {
    let listing = git(
        workspace,
        &["ls-files", "--cached", "--others", "--exclude-standard"],
    );
    let mut files: Vec<String> = listing
        .lines()
        .filter(|path| path.ends_with("budgets.yaml") || path.ends_with("budgets.yml"))
        .filter(|path| {
            let name = path.rsplit('/').next().unwrap();
            (name == "budgets.yaml" || name == "budgets.yml")
                && !path
                    .split('/')
                    .any(|segment| NOT_PRODUCTION.contains(&segment))
        })
        .map(str::to_owned)
        .collect();
    files.sort();
    files.dedup();
    files
}

/// Every Nx target's resolved configuration (target defaults applied), by `project:target`.
fn nx_targets(workspace: &Path) -> Vec<(String, Value)> {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("graph.json");
    let output = Command::new(root().join("node_modules/.bin/nx"))
        .current_dir(workspace)
        .env("NX_DAEMON", "false")
        .arg("graph")
        .arg(format!("--file={}", path.display()))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let graph: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let mut targets = Vec::new();
    for (project, node) in graph["graph"]["nodes"].as_object().unwrap() {
        for (name, target) in node["data"]["targets"].as_object().unwrap() {
            targets.push((format!("{project}:{name}"), target.clone()));
        }
    }
    targets
}

/// A target's shell commands: `options.command` and `options.commands`.
fn commands(target: &Value) -> Vec<String> {
    let options = &target["options"];
    let mut commands: Vec<String> = options["command"]
        .as_str()
        .map(str::to_owned)
        .into_iter()
        .collect();
    for command in options["commands"].as_array().into_iter().flatten() {
        commands.push(
            command
                .as_str()
                .or_else(|| command["command"].as_str())
                .unwrap()
                .to_owned(),
        );
    }
    commands
}

/// An `onebudgetspec check` invocation in `command`: the budgets files it names and
/// where `--save-results` writes its report.
fn budget_check(command: &str) -> Option<(Vec<String>, Option<String>)> {
    let words: Vec<&str> = command.split_whitespace().collect();
    let start = words
        .windows(2)
        .position(|pair| pair == ["onebudgetspec", "check"])?;
    let mut files = Vec::new();
    let mut report = None;
    let mut rest = words[start + 2..].iter();
    while let Some(word) = rest.next() {
        if *word == "--save-results" {
            report = rest.next().map(|value| (*value).to_owned());
        } else if let Some(value) = word.strip_prefix("--save-results=") {
            report = Some(value.to_owned());
        } else if word.ends_with("budgets.yaml") || word.ends_with("budgets.yml") {
            files.push((*word).to_owned());
        }
    }
    Some((files, report))
}

/// Whether an Nx `outputs` entry (`{workspaceRoot}/...`) covers the workspace path `report`.
fn output_covers(output: &str, report: &str) -> bool {
    output
        .strip_prefix("{workspaceRoot}/")
        .is_some_and(|prefix| {
            let prefix = prefix.trim_end_matches('/');
            report == prefix || report.starts_with(&format!("{prefix}/"))
        })
}

fn always(condition: &Yaml) -> bool {
    condition
        .as_str()
        .is_some_and(|text| text.contains("always()"))
}

/// What is wrong with the budget-measurement wiring of `workspace`, one line per fault.
fn audit(workspace: &Path, measurements: &[Entry]) -> Vec<String> {
    let files = budgets_files(workspace);
    let targets = nx_targets(workspace);
    let ci = read_yaml(workspace, ".github/workflows/ci.yml");
    let mut problems = audit_list(workspace, measurements, &files);
    problems.extend(audit_checks(measurements, &files, &targets));
    for entry in measurements {
        problems.extend(audit_entry(workspace, entry, &targets, &ci));
    }
    problems.extend(audit_collectors(workspace, measurements, &ci));
    problems.extend(audit_inputs(workspace));
    problems
}

/// The files this audit reads that no edge from repo-checks reaches: every budgets file
/// and every Nx project configuration and its defaults. As workspace inputs of
/// repo-checks they select it in the affected tier; an edge to the `type:e2e` projects
/// holding them is forbidden.
const AUDITED_INPUTS: &[&str] = &[
    "{workspaceRoot}/**/budgets.yaml",
    "{workspaceRoot}/**/budgets.yml",
    "{workspaceRoot}/**/project.json",
    "{workspaceRoot}/nx.json",
];

/// repo-checks' `default` inputs, which its `test` target reads, hold `AUDITED_INPUTS`.
fn audit_inputs(workspace: &Path) -> Vec<String> {
    let project: Value = serde_json::from_slice(
        &std::fs::read(workspace.join("crates/repo-checks/project.json")).unwrap(),
    )
    .unwrap();
    let test_inputs = &project["targets"]["test"]["inputs"];
    let default = &project["namedInputs"]["default"];
    let mut problems = Vec::new();
    if !test_inputs
        .as_array()
        .is_some_and(|inputs| inputs.iter().any(|input| input == "default"))
    {
        problems.push("repo-checks' test target does not read its default inputs".to_owned());
    }
    for input in AUDITED_INPUTS {
        if !default
            .as_array()
            .is_some_and(|inputs| inputs.iter().any(|value| value == input))
        {
            problems.push(format!("repo-checks' default inputs do not hold {input}"));
        }
    }
    problems
}

/// The list against the budgets files: every file and every budget, both ways.
fn audit_list(workspace: &Path, measurements: &[Entry], files: &[String]) -> Vec<String> {
    let mut problems = Vec::new();
    let listed: Vec<&str> = measurements.iter().map(|entry| entry.file).collect();
    for file in files {
        if !listed.contains(&file.as_str()) {
            problems.push(format!("budgets file {file} is not in MEASUREMENTS"));
        }
    }
    for entry in measurements {
        if !files.iter().any(|file| file == entry.file) {
            problems.push(format!(
                "MEASUREMENTS lists {}, which is not a budgets file",
                entry.file
            ));
            continue;
        }
        let budgets = read_yaml(workspace, entry.file);
        let ids: Vec<&str> = budgets["budgets"]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|budget| budget["id"].as_str().unwrap())
            .collect();
        for id in &ids {
            if !entry.budgets.contains(id) {
                problems.push(format!(
                    "budget {id} of {} is not in MEASUREMENTS",
                    entry.file
                ));
            }
        }
        for id in entry.budgets {
            if !ids.contains(id) {
                problems.push(format!(
                    "MEASUREMENTS lists {id}, which {} does not hold",
                    entry.file
                ));
            }
        }
    }
    problems
}

/// Every Nx target's check of an existing budgets file is the one its entry names, and
/// saves that entry's report.
fn audit_checks(
    measurements: &[Entry],
    files: &[String],
    targets: &[(String, Value)],
) -> Vec<String> {
    let mut problems = Vec::new();
    for (name, target) in targets {
        for command in commands(target) {
            let Some((checked, report)) = budget_check(&command) else {
                continue;
            };
            for file in checked.iter().filter(|file| files.contains(file)) {
                let expected = measurements.iter().find_map(|entry| match entry.coverage {
                    Coverage::Measured {
                        target: owner,
                        report,
                        ..
                    } if entry.file == file && owner == name => Some(report),
                    _ => None,
                });
                match expected {
                    None => problems.push(format!(
                        "{name} checks {file}, but MEASUREMENTS does not name {name} as measuring it"
                    )),
                    Some(expected) if report.as_deref() != Some(expected) => problems.push(format!(
                        "{name} checks {file} without --save-results {expected}"
                    )),
                    Some(_) => {}
                }
            }
        }
    }
    problems
}

/// One measured entry: its target saves its report (named in `outputs` when cached), its
/// command runs that target, and its job runs the command and then uploads the report.
fn audit_entry(
    workspace: &Path,
    entry: &Entry,
    targets: &[(String, Value)],
    ci: &Yaml,
) -> Vec<String> {
    let mut problems = Vec::new();
    let (job, command, target, report) = match entry.coverage {
        Coverage::Measured {
            job,
            command,
            target,
            report,
        } => (job, command, target, report),
        Coverage::NotMeasured { reason } => {
            if reason.trim().is_empty() {
                problems.push(format!(
                    "{} gives no reason CI does not measure it",
                    entry.file
                ));
            }
            return problems;
        }
    };
    match targets.iter().find(|(name, _)| name == target) {
        None => problems.push(format!("Nx target {target} does not exist")),
        Some((_, resolved)) => {
            let checks = commands(resolved)
                .iter()
                .filter_map(|command| budget_check(command))
                .any(|(checked, saved)| {
                    checked.iter().any(|file| file == entry.file)
                        && saved.as_deref() == Some(report)
                });
            if !checks {
                problems.push(format!(
                    "{target} does not check {} saving {report}",
                    entry.file
                ));
            }
            if resolved["cache"].as_bool() == Some(true)
                && !resolved["outputs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|output| output_covers(output.as_str().unwrap(), report))
            {
                problems.push(format!(
                        "{target} is cached but its outputs do not name {report}, so a cached run loses it"
                    ));
            }
        }
    }
    let justfile = std::fs::read_to_string(workspace.join("justfile")).unwrap();
    let (_, target_name) = target.split_once(':').unwrap();
    let recipe = command.strip_prefix("just ").unwrap();
    if !justfile.contains(&format!("{recipe}:\n    bunx nx run-many -t {target_name}")) {
        problems.push(format!("`{command}` does not run Nx target {target_name}"));
    }
    let steps = ci["jobs"][job]["steps"]
        .as_sequence()
        .cloned()
        .unwrap_or_default();
    let Some(measured) = steps
        .iter()
        .position(|step| step["run"].as_str() == Some(command))
    else {
        problems.push(format!("ci.yml job {job} does not run `{command}`"));
        return problems;
    };
    let artifact = format!("{ARTIFACT_PREFIX}{job}");
    let upload = steps[measured + 1..].iter().find(|step| {
        step["uses"]
            .as_str()
            .is_some_and(|uses| uses.starts_with("actions/upload-artifact@"))
            && step["with"]["name"].as_str() == Some(artifact.as_str())
    });
    match upload {
        None => problems.push(format!(
            "ci.yml job {job} does not upload {artifact} after `{command}`"
        )),
        Some(step) => {
            if !always(&step["if"]) {
                problems.push(format!(
                    "{job}'s upload of {artifact} is skipped after a failure"
                ));
            }
            let path = step["with"]["path"].as_str().unwrap_or("");
            if !output_covers(&format!("{{workspaceRoot}}/{path}"), report) {
                problems.push(format!(
                    "{job}'s upload of {artifact} does not hold {report}"
                ));
            }
        }
    }
    problems
}

/// What is wrong with the two `budget-results` jobs: ci.yml's on pull requests and
/// budget-history.yml's on pushes to main.
fn audit_collectors(workspace: &Path, measurements: &[Entry], ci: &Yaml) -> Vec<String> {
    let mut problems = Vec::new();
    let measuring: Vec<&str> = measurements
        .iter()
        .filter_map(|entry| match entry.coverage {
            Coverage::Measured { job, .. } => Some(job),
            Coverage::NotMeasured { .. } => None,
        })
        .collect();
    let history = read_yaml(workspace, ".github/workflows/budget-history.yml");
    for (workflow, job) in [
        ("ci.yml", &ci["jobs"]["budget-results"]),
        ("budget-history.yml", &history["jobs"]["budget-results"]),
    ] {
        problems.extend(audit_collector_job(workflow, job, &measuring));
    }
    problems.extend(audit_pull_request_collector(ci, &measuring));
    problems.extend(audit_push_collector(&history));
    problems
}

/// One `budget-results` job: those three grants alone, and the action collect-only over
/// every measuring job's upload, with no command of its own.
fn audit_collector_job(workflow: &str, job: &Yaml, measuring: &[&str]) -> Vec<String> {
    let mut problems = Vec::new();
    let permissions: Vec<(String, String)> = job["permissions"]
        .as_mapping()
        .into_iter()
        .flatten()
        .map(|(scope, level)| {
            (
                scope.as_str().unwrap().to_owned(),
                level.as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let mut sorted = permissions.clone();
    sorted.sort();
    if sorted
        != [
            ("actions".to_owned(), "read".to_owned()),
            ("contents".to_owned(), "read".to_owned()),
            ("pull-requests".to_owned(), "write".to_owned()),
        ]
    {
        problems.push(format!(
            "{workflow} budget-results holds permissions {permissions:?}"
        ));
    }
    let steps = job["steps"].as_sequence().cloned().unwrap_or_default();
    let collector = steps
        .iter()
        .find(|step| step["uses"].as_str() == Some(COLLECTOR_ACTION));
    let Some(collector) = collector else {
        problems.push(format!(
            "{workflow} budget-results does not run {COLLECTOR_ACTION}"
        ));
        return problems;
    };
    if collector["with"]["collect-only"].as_bool() != Some(true) {
        problems.push(format!("{workflow} budget-results is not collect-only"));
    }
    let pattern = collector["with"]["saved-results-artifacts"]
        .as_str()
        .unwrap_or("");
    for job in measuring {
        let artifact = format!("{ARTIFACT_PREFIX}{job}");
        let read = match pattern.strip_suffix('*') {
            Some(prefix) => artifact.starts_with(prefix),
            None => pattern == artifact,
        };
        if !read {
            problems.push(format!(
                "{workflow} budget-results does not read {artifact}"
            ));
        }
    }
    if steps.iter().any(|step| step.get("run").is_some()) {
        problems.push(format!(
            "{workflow} budget-results runs a command of its own"
        ));
    }
    problems
}

/// ci.yml's job: after every measuring job whatever it did, on pull requests, and never
/// waited on by the required `check`.
fn audit_pull_request_collector(ci: &Yaml, measuring: &[&str]) -> Vec<String> {
    let mut problems = Vec::new();
    let pull_request = &ci["jobs"]["budget-results"];
    let needs: Vec<&str> = pull_request["needs"]
        .as_sequence()
        .into_iter()
        .flatten()
        .filter_map(Yaml::as_str)
        .collect();
    for job in measuring {
        if !needs.contains(job) {
            problems.push(format!("ci.yml budget-results does not run after {job}"));
        }
    }
    let condition = pull_request["if"].as_str().unwrap_or("");
    if !condition.contains("always()") || !condition.contains("github.event_name == 'pull_request'")
    {
        problems.push(format!(
            "ci.yml budget-results must run on every pull request whatever its predecessors did, got if: {condition}"
        ));
    }
    if ci["on"].get("pull_request").is_none() {
        problems.push("ci.yml does not run on pull requests".to_owned());
    }
    let gating = ci["jobs"]["check"]["needs"]
        .as_sequence()
        .cloned()
        .unwrap_or_default();
    if gating
        .iter()
        .any(|need| need.as_str() == Some("budget-results"))
    {
        problems.push("the required check `check` waits for budget-results".to_owned());
    }
    problems
}

/// budget-history.yml: pushes to main alone, the job alone, one concurrency group per
/// pushed commit at the workflow and the job, cancelling nothing.
fn audit_push_collector(history: &Yaml) -> Vec<String> {
    let mut problems = Vec::new();
    let triggers: Vec<&str> = history["on"]
        .as_mapping()
        .into_iter()
        .flatten()
        .filter_map(|(event, _)| event.as_str())
        .collect();
    let branches = &history["on"]["push"]["branches"];
    if triggers != ["push"]
        || branches.as_sequence().map(Vec::len) != Some(1)
        || branches[0].as_str() != Some("main")
    {
        problems.push(format!(
            "budget-history.yml must run on pushes to main alone, got {:?}",
            history["on"]
        ));
    }
    let history_job = &history["jobs"]["budget-results"];
    if history["jobs"].as_mapping().map(serde_norway::Mapping::len) != Some(1)
        || history_job.get("needs").is_some()
    {
        problems.push(
            "budget-history.yml must hold budget-results alone, needing no other job".to_owned(),
        );
    }
    for (scope, concurrency) in [
        ("workflow", &history["concurrency"]),
        ("job", &history_job["concurrency"]),
    ] {
        let group = concurrency["group"].as_str().unwrap_or("");
        if !group.contains("${{ github.sha }}")
            || concurrency["cancel-in-progress"].as_bool() != Some(false)
        {
            problems.push(format!(
                "budget-history.yml's {scope} concurrency must be one group per pushed commit that cancels nothing, got {concurrency:?}"
            ));
        }
    }
    problems
}

#[test]
fn every_budget_is_listed_saved_uploaded_and_collected() {
    let scratch = copy_tree();
    assert_eq!(audit(scratch.path(), MEASUREMENTS), Vec::<String>::new());
}

/// Applies `plant` to a scratch copy and returns what `audit` then reports.
fn planted(plant: impl FnOnce(&Path)) -> Vec<String> {
    let scratch = copy_tree();
    plant(scratch.path());
    audit(scratch.path(), MEASUREMENTS)
}

/// Replaces `from` with `to` in `relative`, which must contain it.
fn edit(workspace: &Path, relative: &str, from: &str, to: &str) {
    let path = workspace.join(relative);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(from), "{relative} must contain {from:?}");
    std::fs::write(path, text.replacen(from, to, 1)).unwrap();
}

const WORKLOAD_BUDGETS: &str = "crates/cargo-prune-superseded/tests/workload/budgets.yaml";
const WORKLOAD_PROJECT: &str = "crates/cargo-prune-superseded/tests/workload/project.json";
const CI: &str = ".github/workflows/ci.yml";
const HISTORY: &str = ".github/workflows/budget-history.yml";
const UPLOAD: &str = "      - uses: actions/upload-artifact@v4\n        if: always()\n        with:\n          name: budget-check-results-check-all\n          path: dist/budget-reports/\n";

#[test]
fn an_unlisted_budgets_file_fails() {
    let problems = planted(|workspace| {
        let directory = workspace.join("crates/cargo-prune-superseded/benches");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("budgets.yaml"),
            "schema_version: 1\nbudgets:\n  - id: planted\n    measure: reported\n    command: [node, planted.mjs]\n    unit: seconds\n    direction: max\n    threshold: 1\n",
        )
        .unwrap();
    });
    assert_eq!(
        problems,
        ["budgets file crates/cargo-prune-superseded/benches/budgets.yaml is not in MEASUREMENTS"]
    );
}

#[test]
fn an_unlisted_budget_fails() {
    let problems = planted(|workspace| {
        let path = workspace.join(WORKLOAD_BUDGETS);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            path,
            text + "  - id: planted-budget\n    measure: reported\n    command: [node, prune-pass-budget.mjs]\n    unit: seconds\n    direction: max\n    threshold: 1\n",
        )
        .unwrap();
    });
    assert_eq!(
        problems,
        [format!(
            "budget planted-budget of {WORKLOAD_BUDGETS} is not in MEASUREMENTS"
        )]
    );
}

#[test]
fn a_check_that_no_longer_saves_its_report_fails() {
    let problems = planted(|workspace| {
        edit(
            workspace,
            WORKLOAD_PROJECT,
            " --save-results dist/budget-reports/prune-workload.json",
            "",
        );
    });
    assert_eq!(
        problems,
        [
            format!(
                "cargo-prune-superseded-workload:workload checks {WORKLOAD_BUDGETS} without --save-results dist/budget-reports/prune-workload.json"
            ),
            format!(
                "cargo-prune-superseded-workload:workload does not check {WORKLOAD_BUDGETS} saving dist/budget-reports/prune-workload.json"
            ),
        ]
    );
}

#[test]
fn a_cached_target_whose_outputs_omit_the_report_fails() {
    let problems = planted(|workspace| {
        edit(
            workspace,
            WORKLOAD_PROJECT,
            "\"cache\": false",
            "\"cache\": true",
        );
        edit(
            workspace,
            WORKLOAD_PROJECT,
            ",\n        \"{workspaceRoot}/dist/budget-reports\"",
            "",
        );
    });
    assert_eq!(
        problems,
        [
            "cargo-prune-superseded-workload:workload is cached but its outputs do not name dist/budget-reports/prune-workload.json, so a cached run loses it"
        ]
    );
}

#[test]
fn a_missing_upload_fails() {
    let problems = planted(|workspace| edit(workspace, CI, UPLOAD, ""));
    assert_eq!(
        problems,
        [
            "ci.yml job check-all does not upload budget-check-results-check-all after `just workload`"
        ]
    );
}

#[test]
fn an_upload_skipped_after_a_failure_fails() {
    let problems = planted(|workspace| {
        edit(
            workspace,
            CI,
            UPLOAD,
            &UPLOAD.replace("        if: always()\n", ""),
        );
    });
    assert_eq!(
        problems,
        ["check-all's upload of budget-check-results-check-all is skipped after a failure"]
    );
}

#[test]
fn a_collector_that_skips_after_a_failure_or_gates_fails() {
    let problems = planted(|workspace| {
        edit(
            workspace,
            CI,
            "if: ${{ always() && github.event_name == 'pull_request' }}",
            "if: github.event_name == 'pull_request'",
        );
        edit(
            workspace,
            CI,
            "needs: [gate, check-all, install, supply-chain, msrv]",
            "needs: [gate, check-all, install, supply-chain, msrv, budget-results]",
        );
    });
    assert_eq!(
        problems,
        [
            "ci.yml budget-results must run on every pull request whatever its predecessors did, got if: github.event_name == 'pull_request'",
            "the required check `check` waits for budget-results",
        ]
    );
}

#[test]
fn a_collector_that_measures_or_holds_extra_grants_fails() {
    let problems = planted(|workspace| {
        edit(workspace, HISTORY, "          collect-only: true\n", "");
        edit(
            workspace,
            HISTORY,
            "      contents: read\n      actions: read\n",
            "      contents: write\n      actions: read\n",
        );
        edit(
            workspace,
            CI,
            "saved-results-artifacts: budget-check-results-*",
            "saved-results-artifacts: budget-check-results-gate",
        );
    });
    assert_eq!(
        problems,
        [
            "ci.yml budget-results does not read budget-check-results-check-all",
            "budget-history.yml budget-results holds permissions [(\"contents\", \"write\"), (\"actions\", \"read\"), (\"pull-requests\", \"write\")]",
            "budget-history.yml budget-results is not collect-only",
        ]
    );
}

#[test]
fn a_push_collector_a_later_push_can_cancel_fails() {
    let problems = planted(|workspace| {
        edit(
            workspace,
            HISTORY,
            "  group: budget-history-${{ github.sha }}\n  cancel-in-progress: false",
            "  group: budget-history-${{ github.ref }}\n  cancel-in-progress: true",
        );
        edit(
            workspace,
            HISTORY,
            "      group: budget-report-${{ github.sha }}",
            "      group: budget-report-${{ github.ref }}",
        );
    });
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(
        problems[0].starts_with("budget-history.yml's workflow concurrency"),
        "{problems:?}"
    );
    assert!(
        problems[1].starts_with("budget-history.yml's job concurrency"),
        "{problems:?}"
    );
}

#[test]
fn a_budgets_file_listed_as_unmeasured_that_ci_checks_fails() {
    let scratch = copy_tree();
    let unmeasured = [Entry {
        file: WORKLOAD_BUDGETS,
        budgets: &["prune-superseded-pass-seconds"],
        coverage: Coverage::NotMeasured {
            reason: "planted: no CI job runs it",
        },
    }];
    assert_eq!(
        audit(scratch.path(), &unmeasured),
        [format!(
            "cargo-prune-superseded-workload:workload checks {WORKLOAD_BUDGETS}, but MEASUREMENTS does not name cargo-prune-superseded-workload:workload as measuring it"
        )]
    );
}

/// The projects `nx affected` selects between two commits of `workspace`.
fn affected_projects(workspace: &Path, base: &str, head: &str) -> Vec<String> {
    let output = Command::new(root().join("node_modules/.bin/nx"))
        .current_dir(workspace)
        .env("NX_DAEMON", "false")
        .args(["show", "projects", "--affected", "--json"])
        .arg(format!("--base={base}"))
        .arg(format!("--head={head}"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Commits a baseline, then each change on its own, returning the commit before and after.
fn commit_change(workspace: &Path, relative: &str, change: impl FnOnce(&Path)) -> (String, String) {
    let base = git(workspace, &["rev-parse", "HEAD"]);
    change(&workspace.join(relative));
    git(workspace, &["add", "-A"]);
    git(
        workspace,
        &["commit", "--quiet", "-m", "chore: affected fixture change"],
    );
    (base, git(workspace, &["rev-parse", "HEAD"]))
}

fn append(path: &Path, text: &str) {
    std::fs::write(path, std::fs::read_to_string(path).unwrap() + text).unwrap();
}

#[test]
fn budgets_and_nx_configuration_changes_select_this_check() {
    let scratch = copy_tree();
    let workspace = scratch.path();
    git(
        workspace,
        &[
            "commit",
            "--quiet",
            "-m",
            "chore: affected fixture baseline",
        ],
    );
    let (base, head) = commit_change(workspace, WORKLOAD_BUDGETS, |path| {
        append(path, "# Budgets-only change.\n");
    });
    assert!(
        affected_projects(workspace, &base, &head).contains(&"repo-checks".to_owned()),
        "a budgets-only change must select repo-checks"
    );
    let (base, head) = commit_change(workspace, WORKLOAD_PROJECT, |path| {
        edit(
            path.parent().unwrap(),
            "project.json",
            "\"projectType\": \"library\",",
            "\"projectType\": \"library\",\n  \"//\": \"Project-only change.\",",
        );
    });
    assert!(
        affected_projects(workspace, &base, &head).contains(&"repo-checks".to_owned()),
        "a workload project.json-only change must select repo-checks"
    );
    let (base, head) = commit_change(
        workspace,
        "crates/cargo-prune-superseded/src/lib.rs",
        |path| append(path, "\n// Source-only change.\n"),
    );
    assert!(
        !affected_projects(workspace, &base, &head).contains(&"repo-checks".to_owned()),
        "a source-only change must not select repo-checks"
    );
}

#[test]
fn dropping_the_audited_inputs_fails_and_deselects_this_check() {
    let scratch = copy_tree();
    let workspace = scratch.path();
    for input in AUDITED_INPUTS {
        edit(
            workspace,
            "crates/repo-checks/project.json",
            &format!(",\n      \"{input}\""),
            "",
        );
    }
    assert_eq!(
        audit(workspace, MEASUREMENTS),
        AUDITED_INPUTS
            .iter()
            .map(|input| format!("repo-checks' default inputs do not hold {input}"))
            .collect::<Vec<_>>()
    );
    git(workspace, &["add", "-A"]);
    git(
        workspace,
        &["commit", "--quiet", "-m", "chore: inputs dropped"],
    );
    let (base, head) = commit_change(workspace, WORKLOAD_BUDGETS, |path| {
        append(path, "# Budgets-only change.\n");
    });
    assert!(
        !affected_projects(workspace, &base, &head).contains(&"repo-checks".to_owned()),
        "without the inputs a budgets-only change no longer selects repo-checks"
    );
}
