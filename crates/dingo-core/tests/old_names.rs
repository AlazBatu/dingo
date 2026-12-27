//! Names Dingo gave up may not come back: `store/old_names.rs` alone knows them.

use std::fs;
use std::path::Path;

const OLD: [&str; 4] = ["orchestrator", "worker", "planner", "reviewer"];

/// Files that have to name them, and words of others that contain one.
const MAY_KNOW: [&str; 2] = ["old_names.rs", "workspace.py"];
const OF_OTHERS: [&str; 3] = [
    "planner_response",
    // Settings of Codex, which starts no run with a name it does not know.
    "approvals_reviewer",
    "approvalsreviewer",
];

fn look(dir: &Path, found: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if !matches!(name.as_str(), "vendor" | "target" | "node_modules") {
                look(&path, found);
            }
            continue;
        }
        if MAY_KNOW.contains(&name.as_str()) {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for (number, line) in text.lines().enumerate() {
            let mut line = line.to_lowercase();
            for word in OF_OTHERS {
                line = line.replace(word, "");
            }
            if OLD.iter().any(|old| line.contains(old)) || OLD.iter().any(|old| name.contains(old))
            {
                found.push(format!("{}:{}", path.display(), number + 1));
            }
        }
    }
}

#[test]
fn old_names_stay_gone() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut found = Vec::new();
    for dir in ["crates", "scripts", ".dingo/roles"] {
        look(&root.join(dir), &mut found);
    }
    assert!(
        found.is_empty(),
        "A CLI is a `provider`; the roles are `alpha`, `hunter`, `scout` and `watchdog`:\n{}",
        found.join("\n")
    );
}
