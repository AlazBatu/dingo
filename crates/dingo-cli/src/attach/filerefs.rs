use super::*;

/// What stands after the last `@` of `input`, while the person still types that word.
pub(crate) fn file_query(input: &str) -> Option<&str> {
    let start = input.rfind(char::is_whitespace).map_or(0, |idx| {
        idx + input[idx..].chars().next().map_or(1, char::len_utf8)
    });
    input[start..].strip_prefix('@')
}

/// Files that git knows or would add, so nothing it ignores. Empty outside a repository.
pub(crate) fn list_project_files(root: &Path) -> Vec<String> {
    const MOST: usize = 50_000;
    let output = std::process::Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(root)
        .stderr(std::process::Stdio::null())
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .take(MOST)
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect()
}

/// The files that fit `query`, best first: the name starts with it, the name has it, the
/// folder has it.
pub(crate) fn suggest_files(input: &str, query: &str, files: &[String]) -> Vec<SlashSuggestion> {
    let wanted = query.to_lowercase();
    let before = &input[..input.len() - query.len()];
    let mut found: Vec<(usize, usize, &String)> = files
        .iter()
        .filter_map(|path| {
            let lower = path.to_lowercase();
            let name = lower.rsplit('/').next().unwrap_or(&lower);
            let rank = if name.starts_with(&wanted) {
                0
            } else if name.contains(&wanted) {
                1
            } else if lower.contains(&wanted) {
                2
            } else {
                return None;
            };
            Some((rank, path.len(), path))
        })
        .collect();
    found.sort();
    found
        .into_iter()
        .take(30)
        .map(|(_, _, path)| SlashSuggestion {
            label: truncate_start(path, 44),
            insert_text: format!("{before}{path} "),
            description: String::new(),
        })
        .collect()
}

fn clean_rel_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Expands safe workspace-scoped `@path` tokens into appended `<referenced_file>` blocks.
pub fn expand_at_file_references(project_root: &Path, input: &str) -> (String, Vec<String>) {
    const MAX_FILES: usize = 5;
    const MAX_FILE_BYTES: usize = 24 * 1024;

    let base = clean_rel_path(project_root);
    let mut attached_paths = Vec::new();
    let mut seen = HashSet::new();
    let mut blocks = Vec::new();

    for token in input.split_whitespace() {
        if attached_paths.len() >= MAX_FILES {
            break;
        }
        let Some(raw_ref) = token.strip_prefix('@') else {
            continue;
        };
        if raw_ref.is_empty() {
            continue;
        }

        let trimmed_ref = raw_ref.trim_end_matches(&[',', '.', ':', ';', ')', ']', '"', '\''][..]);
        let candidates = if trimmed_ref != raw_ref {
            vec![raw_ref, trimmed_ref]
        } else {
            vec![raw_ref]
        };

        for cand in candidates {
            if cand.is_empty() {
                continue;
            }
            let p = Path::new(cand);
            let joined = if p.is_absolute() {
                p.to_path_buf()
            } else {
                project_root.join(p)
            };
            let cleaned = clean_rel_path(&joined);
            if !cleaned.starts_with(&base) || !cleaned.is_file() {
                continue;
            }
            let rel = cleaned
                .strip_prefix(&base)
                .unwrap_or(&cleaned)
                .to_string_lossy()
                .replace('\\', "/");
            if rel.is_empty() || !seen.insert(rel.clone()) {
                break;
            }
            if let Ok(bytes) = fs::read(&cleaned) {
                let mut text = String::from_utf8_lossy(&bytes).into_owned();
                if text.len() > MAX_FILE_BYTES {
                    let mut end = MAX_FILE_BYTES;
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    text.truncate(end);
                    text.push_str("\n… [truncated]");
                }
                blocks.push(format!(
                    "<referenced_file path=\"{rel}\">\n{text}\n</referenced_file>"
                ));
                attached_paths.push(rel);
            }
            break;
        }
    }

    if blocks.is_empty() {
        (input.to_owned(), attached_paths)
    } else {
        (
            format!("{input}\n\n{}", blocks.join("\n\n")),
            attached_paths,
        )
    }
}

/// Expands `$skill-name` tokens into appended `<active_skill>` blocks using discovered skills.
pub fn expand_skill_references(project_root: &Path, input: &str) -> (String, Vec<String>) {
    let home = crate::home_dir();
    expand_skill_references_with(project_root, home.as_deref(), input)
}

/// Same as [`expand_skill_references`] with an explicit `home_dir` for deterministic tests.
pub fn expand_skill_references_with(
    project_root: &Path,
    home_dir: Option<&Path>,
    input: &str,
) -> (String, Vec<String>) {
    const MAX_SKILLS: usize = 3;
    const MAX_SKILL_BYTES: usize = 24 * 1024;

    let mut attached_skills = Vec::new();
    let mut seen = HashSet::new();
    let mut blocks = Vec::new();

    for token in input.split_whitespace() {
        if attached_skills.len() >= MAX_SKILLS {
            break;
        }
        let Some(raw_ref) = token.strip_prefix('$') else {
            continue;
        };
        let cleaned =
            raw_ref.trim_end_matches(&[',', '.', ':', ';', ')', ']', '"', '\'', '!', '?'][..]);
        if cleaned.is_empty() {
            continue;
        }
        let key = cleaned.to_ascii_lowercase();
        if seen.contains(&key) {
            continue;
        }
        let Some(skill) = dingo_core::skills::load_skill_with(project_root, home_dir, cleaned)
        else {
            continue;
        };
        seen.insert(key);

        let mut body = skill.body;
        if body.len() > MAX_SKILL_BYTES {
            let mut end = MAX_SKILL_BYTES;
            while !body.is_char_boundary(end) {
                end -= 1;
            }
            body.truncate(end);
            body.push_str("\n… [truncated]");
        }
        blocks.push(format!(
            "<active_skill name=\"{}\" path=\"{}\">\n{body}\n</active_skill>",
            skill.name,
            skill.path.display()
        ));
        attached_skills.push(format!("${}", skill.name));
    }

    if blocks.is_empty() {
        (input.to_owned(), attached_skills)
    } else {
        (
            format!(
                "{input}\n\nFollow the instructions in the attached <active_skill> block(s) for this task.\n\n{}",
                blocks.join("\n\n")
            ),
            attached_skills,
        )
    }
}

/// Expands both `@path` file references and `$skill` references in a user prompt.
pub fn expand_prompt_references(project_root: &Path, input: &str) -> (String, Vec<String>) {
    let (with_files, mut attached) = expand_at_file_references(project_root, input);
    let (with_skills, skills) = expand_skill_references(project_root, &with_files);
    attached.extend(skills);
    (with_skills, attached)
}
