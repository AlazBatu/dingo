//! The command line of `dingo-mask`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use dingo_mask::{key_store, mask, unmask, Error, Existing, KeySource, Report, Rules, Vault};

/// The work is done, but some files were refused.
const SOME_REFUSED: u8 = 3;

const STARTER_RULES: &str = include_str!("starter-rules.toml");

const ABOUT_NUMBERS: &str = "\
Numbers: the rule \"multiply\" blurs, it does not hide. All these numbers share one factor, and a \
handful of exact amounts is enough to find it within a second, without knowing any of them. Use \
\"code\" for salaries and for whatever nobody may see. Do not multiply quantities, ratios and \
percents: an amount divided by a multiplied quantity is the real price.";

/// Gives an agent a copy of office files without the real names and numbers, and turns its work
/// back on this computer.
#[derive(Parser)]
#[command(version, after_help = ABOUT_NUMBERS)]
struct Cli {
    /// The encrypted file with the real values [default: in your data folder]
    #[arg(long, global = true, value_name = "FILE")]
    vault: Option<PathBuf>,
    /// A file with the key of the vault, 64 hex digits, instead of the system's key store
    #[arg(long, global = true, value_name = "FILE")]
    key_file: Option<PathBuf>,
    /// What the columns of your files hold
    #[arg(long, global = true, value_name = "FILE", default_value = dingo_mask::RULES_FILE)]
    rules: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Make a vault, and a rules file to fill in
    Init,
    /// Write a masked copy of a folder
    Mask(Folders),
    /// Write a copy of a masked folder with the real values
    Unmask(Folders),
    /// Show what the vault holds, without values
    Status,
}

#[derive(Args)]
struct Folders {
    folder: PathBuf,
    to: PathBuf,
    /// Write over files that are already in the target
    #[arg(long)]
    overwrite: bool,
}

impl Folders {
    fn existing(&self) -> Existing {
        if self.overwrite {
            Existing::Overwrite
        } else {
            Existing::Refuse
        }
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("dingo-mask: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> dingo_mask::Result<ExitCode> {
    let vault = cli.vault.or_else(default_vault);
    let vault = vault.ok_or(Error::Folder("there is no home folder; name a --vault"))?;
    let keys = cli.key_file.map_or(KeySource::System, KeySource::File);
    match cli.command {
        Command::Init => init(&vault, &keys, &cli.rules),
        Command::Mask(folders) => {
            let rules = Rules::read(&cli.rules)?;
            let mut vault = Vault::open_to_write(&vault, &keys)?;
            let existing = folders.existing();
            let report = mask(&folders.folder, &folders.to, &rules, &mut vault, existing)?;
            Ok(show_masked(&report))
        }
        Command::Unmask(folders) => {
            let rules = Rules::read(&cli.rules)?;
            let vault = Vault::open(&vault, &keys)?;
            let existing = folders.existing();
            let report = unmask(&folders.folder, &folders.to, &rules, &vault, existing)?;
            Ok(show_unmasked(&report))
        }
        Command::Status => status(&vault, &keys),
    }
}

fn default_vault() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let data = if cfg!(windows) {
        PathBuf::from(set("LOCALAPPDATA")?)
    } else if let Some(data) = set("XDG_DATA_HOME") {
        PathBuf::from(data)
    } else {
        Path::new(&set("HOME")?).join(".local/share")
    };
    Some(data.join("dingo-mask").join("vault"))
}

fn init(vault: &Path, keys: &KeySource, rules: &Path) -> dingo_mask::Result<ExitCode> {
    Vault::create(vault, keys)?;
    println!("Made a vault: {}", vault.display());
    match keys {
        KeySource::System => println!("Its key is in: {}", key_store::name()),
        _ => println!("Its key stays in the file you gave."),
    }
    println!("Without the vault and its key, nothing can be turned back. Back up both, apart.");
    let new = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(rules);
    match new {
        Ok(mut file) => {
            std::io::Write::write_all(&mut file, STARTER_RULES.as_bytes())?;
            println!("Now say what your columns hold: {}", rules.display());
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            println!("Kept your rules: {}", rules.display());
        }
        Err(err) => return Err(err.into()),
    }
    Ok(ExitCode::SUCCESS)
}

fn status(path: &Path, keys: &KeySource) -> dingo_mask::Result<ExitCode> {
    let status = Vault::open(path, keys)?.status();
    println!("Vault: {}", path.display());
    println!("Values: {}", status.kinds.values().sum::<usize>());
    for (kind, count) in &status.kinds {
        println!("  {kind}: {count}");
    }
    if status.too_short > 0 {
        println!(
            "{} too short to be looked for in free text. They are only masked in their columns.",
            status.too_short
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn show_masked(report: &Report) -> ExitCode {
    println!("Masked files: {}", report.written);
    for (kind, count) in &report.replaced {
        println!("  {kind}: {count} replaced");
    }
    if report.other_spelling > 0 {
        println!(
            "Names in another spelling: {}. Kişi_014v2 is the same as Kişi_014, written another way.",
            report.other_spelling
        );
    }
    if report.unclear > 0 {
        println!(
            "Names that fit several people or companies: {}. They start with Belirsiz (unclear), \
             and their number belongs to nobody.",
            report.unclear
        );
    }
    if report.not_numbers > 0 {
        println!(
            "Cells to multiply that are no number, and were hidden: {}",
            report.not_numbers
        );
    }
    if report.not_searched > 0 {
        println!(
            "Cells that can hold several names: {}. A part that looks like a department, a place or \
             a single letter was not searched for in the texts, nor were the names on both sides of \
             an \"&\" or a \"ve\", or a name alone that has other words beside it.",
            report.not_searched
        );
    }
    if !report.unruled.is_empty() {
        println!("No rule for these. Their cells were hidden:");
        for (file, place) in &report.unruled {
            println!("  {file}: {place}");
        }
    }
    if !report.counted.is_empty() {
        println!(
            "These look like a quantity or a ratio, and are multiplied. An amount divided by such a \
             number is the real price. Use keep or code for them:"
        );
        for (file, place) in &report.counted {
            println!("  {file}: {place}");
        }
    }
    if !report.crossed.is_empty() {
        println!(
            "Formulas here multiply or divide two multiplied numbers. A product comes out wrong in \
             the copy, and a ratio is the real one:"
        );
        for (file, place) in &report.crossed {
            println!("  {file}: {place}");
        }
    }
    if !report.dropped.is_empty() {
        println!("These copies are without a part that cannot be masked:");
        for (file, what) in &report.dropped {
            println!("  {file}: {what}");
        }
    }
    if !report.left.is_empty() {
        println!("Read these before you share them. Places that may show a value, and stayed:");
        for left in &report.left {
            let reasons = [
                (left.inside, "inside other words"),
                (left.tiny, "too short"),
                (left.unnamed, "from places without a rule"),
                (left.alone, "one name alone, or an ordinary word"),
            ];
            let reasons = reasons.iter().filter(|(count, _)| *count > 0);
            let reasons = reasons.map(|(count, what)| format!("{count} {what}"));
            let reasons = reasons.collect::<Vec<_>>().join(", ");
            println!("  {}: {reasons}", left.file);
        }
    }
    if report.free_text > 0 {
        println!(
            "Read the {} text files before you share them: only names that the vault knows are \
             found there.",
            report.free_text
        );
    }
    println!("Names of files and folders are only changed where they hold a known name.");
    show_skipped(report)
}

fn show_unmasked(report: &Report) -> ExitCode {
    println!("Files with real values: {}", report.written);
    println!("Pseudonyms turned back: {}", report.turned_back);
    println!("Numbers are only turned back in columns with the rule multiply.");
    if !report.unknown.is_empty() {
        println!("The vault does not know these, or a word touches them. They stayed as they are:");
        for pseudonym in &report.unknown {
            println!("  {pseudonym}");
        }
    }
    show_skipped(report)
}

fn show_skipped(report: &Report) -> ExitCode {
    if !report.left_out.is_empty() {
        println!("Left out (hidden files, links and the rules):");
        for file in &report.left_out {
            println!("  {file}");
        }
    }
    if report.refused.is_empty() {
        return ExitCode::SUCCESS;
    }
    println!("NOT copied:");
    for (file, why) in &report.refused {
        println!("  {file}: {why}");
    }
    ExitCode::from(SOME_REFUSED)
}
