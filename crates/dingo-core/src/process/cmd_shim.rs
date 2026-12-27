//! Reads the `.cmd` wrappers that package managers put on `PATH`, to start what they start.
//!
//! npm, pnpm, yarn, Volta and mise install a CLI on Windows as a small script that hands its
//! arguments to the real program with `%*`. Only `cmd.exe` can run that script, and `cmd.exe`
//! cuts an argument at a line break, expands `%NAME%` in it and holds 8,191 characters. Starting
//! the program without the script has none of these limits.
//!
//! Every line of the script has to be one that is known here. A script with any other line may
//! do more than start a program, as Dingo's own shims do, and stays with `cmd.exe`.
//!
//! Paths are plain text with Windows rules, so the tests run on every system.

use std::io;

/// What a wrapper starts: put `args` before the arguments of the caller.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ShimTarget {
    pub program: String,
    pub args: Vec<String>,
    /// Folders the wrapper puts in front of `NODE_PATH`, as pnpm does.
    pub node_path: Option<String>,
}

/// The file system as the wrapper sees it.
pub(super) trait Files {
    fn read(&self, path: &str) -> Option<String>;
    fn is_file(&self, path: &str) -> bool;
    /// Looks up a program that is named without a folder.
    fn find_on_path(&self, name: &str) -> Option<String>;
}

/// yarn's wrapper starts another wrapper, and that one the program.
const MAX_NESTING: usize = 4;

/// What the wrapper at `shim` starts, or `None` when only `cmd.exe` can tell. Fails when the
/// wrapper is clear but what it starts is not there.
pub(super) fn shim_target(shim: &str, files: &dyn Files) -> io::Result<Option<ShimTarget>> {
    let mut shim = crate::cli_settings::without_verbatim_prefix(shim);
    let mut args: Vec<String> = Vec::new();
    let mut node_path = None;
    for _ in 0..MAX_NESTING {
        let Some(found) = files.read(&shim).and_then(|text| parse(&text, &shim)) else {
            return Ok(None);
        };
        node_path = node_path.or(found.node_path);
        args.splice(0..0, found.args);
        let program = locate(&found.program, &shim, files)?;
        // The program of a Node.js CLI is Node.js, so look for the script as well.
        if let Some(script) = args.first().filter(|arg| is_full_path(arg)) {
            if !files.is_file(script) {
                return Err(missing(&shim, script));
            }
        }
        match extension(&program).as_str() {
            "exe" | "com" => {
                return Ok(Some(ShimTarget {
                    program,
                    args,
                    node_path,
                }))
            }
            "cmd" | "bat" => shim = program,
            _ => return Ok(None),
        }
    }
    Ok(None)
}

fn locate(program: &str, shim: &str, files: &dyn Files) -> io::Result<String> {
    if program.contains(['\\', '/']) {
        return if files.is_file(program) {
            Ok(program.to_owned())
        } else {
            Err(missing(shim, program))
        };
    }
    let beside = format!("{}{program}.exe", folder(shim));
    if files.is_file(&beside) {
        return Ok(beside);
    }
    files.find_on_path(program).ok_or_else(|| {
        let install = if program.eq_ignore_ascii_case("node") {
            "Install Node.js from https://nodejs.org"
        } else {
            "Install it"
        };
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("{shim} needs the program '{program}', which is not in Dingo's PATH. {install}, then restart Dingo."),
        )
    })
}

fn missing(shim: &str, path: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("{shim} starts {path}, but that file does not exist. Install the program again."),
    )
}

/// What one wrapper says it starts, before anything is looked up.
fn parse(text: &str, shim: &str) -> Option<ShimTarget> {
    let mut interpreter = None;
    let mut node_path = None;
    let mut commands: Vec<Vec<String>> = Vec::new();
    for line in text.lines() {
        let line = line.trim().trim_start_matches('@').trim_start();
        let lower = line.to_ascii_lowercase();
        if let Some(start) = lower.strip_suffix("%*") {
            // npm puts the window title and the command on one line.
            let known = "endlocal & goto #_undefined_# 2>nul || title %comspec% & ";
            let from = if lower.starts_with(known) {
                known.len()
            } else {
                0
            };
            commands.push(words(&line[from..start.len()])?);
        } else if let Some(setting) = lower.strip_prefix("set ") {
            let value = line[line.len() - setting.len()..].trim().trim_matches('"');
            let (name, value) = value.split_once('=')?;
            match name.to_ascii_lowercase().as_str() {
                "dp0" | "pathext" => {}
                // The last one is the name without a folder. `locate` looks beside the wrapper.
                "_prog" => interpreter = Some(value.to_owned()),
                "node_path" if value.to_ascii_lowercase().contains("%node_path%") => {}
                "node_path" => node_path = Some(expand(value, shim, None)?),
                _ => return None,
            }
        } else if !is_plumbing(&lower) {
            return None;
        }
    }
    // With and without Node.js beside the wrapper, the rest of the command is the same.
    let (command, others) = commands.split_last()?;
    let (program, args) = command.split_first()?;
    if others.iter().any(|other| other.get(1..) != Some(args)) {
        return None;
    }
    let expand = |word: &String| expand(word, shim, interpreter.as_deref());
    Some(ShimTarget {
        program: expand(program)?,
        args: args.iter().map(expand).collect::<Option<_>>()?,
        node_path,
    })
}

/// Whether a line, in lower case, is one that only prepares the command.
fn is_plumbing(line: &str) -> bool {
    matches!(
        line,
        "" | "echo off"
            | "goto start"
            | ":find_dp0"
            | "exit /b"
            | "exit /b %errorlevel%"
            | ":start"
            | "setlocal"
            | "endlocal"
            | "call :find_dp0"
            | "if not defined node_path ("
            | ") else ("
            | ")"
    ) || line.starts_with("rem ")
        || line.starts_with("::")
        || [r#"if exist "%dp0%\"#, r#"if exist "%~dp0\"#]
            .iter()
            .any(|start| line.starts_with(start) && line.ends_with(r#".exe" ("#))
}

/// Splits a command into words. `None` when it does more than start one program.
fn words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut is_quoted = false;
    for ch in command.chars() {
        match ch {
            '"' => is_quoted = !is_quoted,
            ' ' | '\t' if !is_quoted => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            '&' | '|' | '<' | '>' | '^' | '(' | ')' if !is_quoted => return None,
            _ => word.push(ch),
        }
    }
    if is_quoted {
        return None;
    }
    if !word.is_empty() {
        words.push(word);
    }
    if words
        .first()
        .is_some_and(|w| w.eq_ignore_ascii_case("call"))
    {
        words.remove(0);
    }
    Some(words)
}

/// Fills in the names a wrapper uses. `None` when it uses another one.
fn expand(word: &str, shim: &str, interpreter: Option<&str>) -> Option<String> {
    let folder = folder(shim);
    let file = &shim[folder.len()..];
    let name = file.rsplit_once('.').map_or(file, |(name, _)| name);
    let mut out = String::new();
    let mut rest = word;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let lower = rest.to_ascii_lowercase();
        let is_folder = lower.starts_with("%dp0%") || lower.starts_with("%~dp0");
        let (value, len) = if is_folder {
            (folder, 5)
        } else if lower.starts_with("%~n0") {
            (name, 4)
        } else if lower.starts_with("%_prog%") {
            (interpreter?, 7)
        } else {
            return None;
        };
        out.push_str(value);
        rest = &rest[len..];
        // The folder ends with a backslash, and wrappers add another one.
        if out.ends_with('\\') {
            rest = rest.trim_start_matches('\\');
        }
    }
    out.push_str(rest);
    Some(out)
}

/// The folder of a file, with the separator at its end.
fn folder(path: &str) -> &str {
    &path[..path.rfind(['\\', '/']).map_or(0, |at| at + 1)]
}

fn extension(path: &str) -> String {
    let file = &path[folder(path).len()..];
    file.rsplit_once('.')
        .map_or_else(String::new, |(_, ext)| ext.to_ascii_lowercase())
}

fn is_full_path(text: &str) -> bool {
    text.starts_with(r"\\")
        || matches!(text.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Files by path. A program on `PATH` is a file in `C:\path`.
    struct Disk(BTreeMap<&'static str, String>);

    impl Files for Disk {
        fn read(&self, path: &str) -> Option<String> {
            self.0.get(path).cloned()
        }
        fn is_file(&self, path: &str) -> bool {
            self.0.contains_key(path)
        }
        fn find_on_path(&self, name: &str) -> Option<String> {
            Some(format!(r"C:\path\{name}.exe")).filter(|path| self.is_file(path))
        }
    }

    fn disk(files: &[(&'static str, &str)]) -> Disk {
        Disk(
            files
                .iter()
                .map(|(path, text)| (*path, (*text).to_owned()))
                .collect(),
        )
    }

    fn target(program: &str, args: &[&str]) -> ShimTarget {
        ShimTarget {
            program: program.to_owned(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            node_path: None,
        }
    }

    /// What npm writes for a CLI in JavaScript.
    const NPM_NODE: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  SET \"_prog=node\"\r\n  SET PATHEXT=%PATHEXT:;.JS;=;%\r\n)\r\n\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n";
    /// What npm writes for a CLI that is a program.
    const NPM_EXE: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\"   %*\r\n";
    const CODEX: &str = r"C:\Users\Ada L\npm\codex.cmd";
    const CODEX_JS: &str = r"C:\Users\Ada L\npm\node_modules\@openai\codex\bin\codex.js";

    #[test]
    fn npm_wrappers_start_node_beside_them_or_from_path() {
        let files = [(CODEX, NPM_NODE), (CODEX_JS, ""), (r"C:\path\node.exe", "")];
        let found = shim_target(CODEX, &disk(&files)).unwrap();
        assert_eq!(found, Some(target(r"C:\path\node.exe", &[CODEX_JS])));

        let beside = r"C:\Users\Ada L\npm\node.exe";
        let files = [&files[..], &[(beside, "")]].concat();
        let found = shim_target(&format!(r"\\?\{CODEX}"), &disk(&files)).unwrap();
        assert_eq!(found, Some(target(beside, &[CODEX_JS])));
    }

    #[test]
    fn npm_wrappers_of_a_program_start_it() {
        let shim = r"C:\npm\claude.cmd";
        let exe = r"C:\npm\node_modules\@anthropic-ai\claude-code\bin\claude.exe";
        let found = shim_target(shim, &disk(&[(shim, NPM_EXE), (exe, "")])).unwrap();
        assert_eq!(found, Some(target(exe, &[])));
    }

    #[test]
    fn pnpm_wrappers_keep_node_path() {
        let shim = r"C:\pnpm\opencode.cmd";
        let script = r"C:\pnpm\global\5\node_modules\opencode-ai\bin\opencode";
        let text = "@SETLOCAL\r\n@IF NOT DEFINED NODE_PATH (\r\n  @SET \"NODE_PATH=C:\\pnpm\\a;C:\\pnpm\\b\"\r\n) ELSE (\r\n  @SET \"NODE_PATH=C:\\pnpm\\a;C:\\pnpm\\b;%NODE_PATH%\"\r\n)\r\n@IF EXIST \"%~dp0\\node.exe\" (\r\n  \"%~dp0\\node.exe\"  \"%~dp0\\global\\5\\node_modules\\opencode-ai\\bin\\opencode\" %*\r\n) ELSE (\r\n  @SET PATHEXT=%PATHEXT:;.JS;=;%\r\n  node  \"%~dp0\\global\\5\\node_modules\\opencode-ai\\bin\\opencode\" %*\r\n)\r\n";
        let files = disk(&[(shim, text), (script, ""), (r"C:\path\node.exe", "")]);
        let found = shim_target(shim, &files).unwrap().expect("understood");
        assert_eq!(found.program, r"C:\path\node.exe");
        assert_eq!(found.args, [script]);
        assert_eq!(found.node_path.as_deref(), Some(r"C:\pnpm\a;C:\pnpm\b"));
    }

    #[test]
    fn a_wrapper_may_start_another_wrapper() {
        // yarn, and Scoop for an app that ships a script.
        let shim = r"C:\Yarn\bin\codex.cmd";
        let text = format!("@rem {CODEX}\r\n@\"{CODEX}\" %*\r\n");
        let files = disk(&[
            (shim, &text),
            (CODEX, NPM_NODE),
            (CODEX_JS, ""),
            (r"C:\path\node.exe", ""),
        ]);
        let found = shim_target(shim, &files).unwrap();
        assert_eq!(found, Some(target(r"C:\path\node.exe", &[CODEX_JS])));

        let itself = disk(&[(shim, "@\"%~dp0\\codex.cmd\" %*")]);
        assert_eq!(shim_target(shim, &itself).unwrap(), None);
    }

    #[test]
    fn version_managers_get_the_name_of_the_wrapper() {
        let shim = r"C:\Volta\bin\claude.cmd";
        let text = "@echo off\r\nvolta run %~n0 %*\r\n";
        let files = disk(&[(shim, text), (r"C:\path\volta.exe", "")]);
        let found = shim_target(shim, &files).unwrap();
        assert_eq!(
            found,
            Some(target(r"C:\path\volta.exe", &["run", "claude"]))
        );
    }

    #[test]
    fn scripts_that_do_more_stay_with_cmd() {
        let dingo = crate::cli_shims::shim_script_windows("claude", std::path::Path::new("dingo"));
        for text in [
            dingo.as_str(),
            "@echo off\r\ncd /d D:\\work\r\nC:\\npm\\claude.exe %*\r\n",
            "@echo off\r\nset \"TOKEN=x\"\r\nC:\\npm\\claude.exe %*\r\n",
            "@C:\\npm\\claude.exe --profile %WORK% %*\r\n",
            "@C:\\npm\\claude.exe --debug & C:\\npm\\claude.exe %*\r\n",
            "@C:\\npm\\claude.exe --fast\r\n",
            "",
        ] {
            let shim = r"C:\npm\claude.cmd";
            let files = disk(&[(shim, text), (r"C:\npm\claude.exe", "")]);
            assert_eq!(shim_target(shim, &files).unwrap(), None, "{text}");
        }
    }

    #[test]
    fn what_is_missing_is_named_with_the_way_out() {
        let no_node = disk(&[(CODEX, NPM_NODE), (CODEX_JS, "")]);
        let error = shim_target(CODEX, &no_node).unwrap_err().to_string();
        assert!(error.contains("needs the program 'node'"), "{error}");
        assert!(error.contains("https://nodejs.org"), "{error}");
        assert!(error.contains("restart Dingo"), "{error}");

        let half_removed = disk(&[(CODEX, NPM_NODE), (r"C:\path\node.exe", "")]);
        let error = shim_target(CODEX, &half_removed).unwrap_err().to_string();
        assert!(error.contains(CODEX_JS), "{error}");
        assert!(error.contains("Install the program again"), "{error}");
    }
}
