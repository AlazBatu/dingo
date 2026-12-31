//! The command line of `dingo-mask`.

use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use dingo_mask::names::{self, Answer, Answered, List};
use dingo_mask::suspects::{Guess, Suspect};
use dingo_mask::{key_store, mask, unmask, Error, Existing, KeySource, Report, Rules, Vault};

/// The work is done, but some files were refused.
const SOME_REFUSED: u8 = 3;

const STARTER_RULES: &str = include_str!("starter-rules.toml");

const ABOUT_NUMBERS: &str = "\
Numbers: the rule \"multiply\" blurs, it does not hide. All these numbers share one factor, and a \
handful of exact amounts is enough to find it within a second, without knowing any of them. Use \
\"code\" for salaries and for whatever nobody may see. Do not multiply quantities, ratios and \
percents: an amount divided by a multiplied quantity is the real price.";

const ABOUT_NAMES: &str = "\
This list holds real names, so it is for your eyes only. When the output is no terminal, as when \
an agent runs this command, nothing is printed without --show-names: whoever reads the output then \
sees the names. This keeps names from getting out by mistake. It does not stop a program that may \
open your vault and wants them: it can give --show-names, and it can run unmask.";

const ABOUT_ANSWERS: &str = "\
In a terminal this asks about one word after the other. Otherwise it reads one answer from each \
line of the standard input, and keeps all of them or none:

    person Deniz Kaya
    company Vestell
    harmless Kutu

A later answer about the same word replaces the earlier one. Names are no arguments of this \
command, because other programs can read those and your shell keeps them in its history. An \
echo with a name in it has the same problem.";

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
    /// List the words in a masked copy that can still be names, for your eyes only
    #[command(after_help = ABOUT_NAMES)]
    Names(Names),
    /// Say which of these words are a person, a company or harmless
    #[command(after_help = ABOUT_ANSWERS)]
    Answer {
        /// The masked copy
        masked: PathBuf,
    },
    /// Show what the vault holds, without values
    Status,
}

#[derive(Args)]
struct Names {
    /// The masked copy
    masked: PathBuf,
    /// Print the real names although the output is no terminal
    #[arg(long)]
    show_names: bool,
    /// Also list what you answered before
    #[arg(long)]
    answered: bool,
    /// Print everything as JSON, for another program
    #[arg(long)]
    json: bool,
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
            Ok(show_masked(&report, &folders.to))
        }
        Command::Unmask(folders) => {
            let rules = Rules::read(&cli.rules)?;
            let vault = Vault::open(&vault, &keys)?;
            let existing = folders.existing();
            let report = unmask(&folders.folder, &folders.to, &rules, &vault, existing)?;
            Ok(show_unmasked(&report))
        }
        Command::Names(what) => {
            if !what.show_names && !std::io::stdout().is_terminal() {
                return Err(Error::Folder(
                    "the list holds real names and the output is no terminal, so it was not \
                     printed; --show-names prints it for whoever reads the output",
                ));
            }
            let rules = Rules::read(&cli.rules)?;
            let list = names::list(&what.masked, &rules, &Vault::open(&vault, &keys)?)?;
            show_names(&what, &list)
        }
        Command::Answer { masked } => {
            let rules = Rules::read(&cli.rules)?;
            let list = || names::list(&masked, &rules, &Vault::open(&vault, &keys)?);
            let (list, answers) = if std::io::stdin().is_terminal() {
                if !std::io::stdout().is_terminal() {
                    return Err(Error::Folder(
                        "the questions hold real names and the output is no terminal, so nothing \
                         was asked",
                    ));
                }
                let list = list()?;
                let answers = ask(&list, &mut std::io::stdin().lock())?;
                if answers.is_empty() {
                    println!("Nothing was answered.");
                    return Ok(ExitCode::SUCCESS);
                }
                (list, answers)
            } else {
                let mut input = Vec::new();
                std::io::stdin().read_to_end(&mut input)?;
                let answers = names::parse(&input)?;
                (list()?, answers)
            };
            // Only now, so that no other run waits while somebody thinks.
            let mut vault = Vault::open_to_write(&vault, &keys)?;
            let new = names::answer(&list, &answers, &mut vault)?;
            println!("New answers: {new}");
            if new > 0 {
                println!(
                    "The copy is still as it was. Run mask again with --overwrite to change it. A \
                     file with one of these names in its own name gets a new one, so delete the \
                     old file."
                );
            }
            Ok(ExitCode::SUCCESS)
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
    if status.harmless > 0 {
        println!("Words you called harmless: {}", status.harmless);
    }
    Ok(ExitCode::SUCCESS)
}

fn show_names(what: &Names, list: &List) -> dingo_mask::Result<ExitCode> {
    if what.json {
        let json = serde_json::to_string(list).map_err(std::io::Error::from)?;
        println!("{json}");
        return Ok(done(&list.unread));
    }
    println!(
        "Words that can still be names: {}. Real names, for your eyes only.",
        list.open.len()
    );
    show_suspects(&list.open);
    if !list.still_there.is_empty() {
        println!(
            "\nYou called these a person or a company, and the copy still has them. Mask the folder \
             again. What stays after that is in an old file, or it is too short to be hidden in a \
             text: change it in your own file."
        );
        show_suspects(&list.still_there);
    }
    if what.answered && !list.answered.is_empty() {
        println!("\nYour answers so far:");
        for one in &list.answered {
            println!("  {} {}", word(one.answer), printable(&one.name));
        }
    }
    if !list.open.is_empty() {
        println!("\nTo answer: dingo-mask answer {}", what.masked.display());
    }
    show_unread(list);
    Ok(done(&list.unread))
}

fn show_unread(list: &List) {
    if !list.unread.is_empty() {
        println!("\nThese files could not be read, so names in them may be missing here:");
        for (file, why) in &list.unread {
            println!("  {}: {why}", printable(file));
        }
    }
}

fn show_suspects(suspects: &[Suspect]) {
    for (number, one) in (1..).zip(suspects) {
        println!("\n{number:>4}. {}", about(one));
    }
}

/// Two lines about a word: why it is asked about, and where it stands.
fn about(one: &Suspect) -> String {
    let places = match one.places {
        1 => "1 place".to_owned(),
        places => format!("{places} places"),
    };
    let guess = match one.guess {
        Guess::Person => "person",
        Guess::Company => "company",
    };
    let mut extras = String::new();
    if one.unlikely {
        extras.push_str("; unlikely");
    }
    if !one.also.is_empty() {
        let also = one
            .also
            .iter()
            .map(|s| printable(s))
            .collect::<Vec<_>>()
            .join(", ");
        extras.push_str(&format!("; also: {also}"));
    }
    if let Some(like) = &one.like {
        extras.push_str(&format!("; like: {}", printable(like)));
    }
    let example = &one.example;
    format!(
        "{} ({places}) [{guess}{extras}]: {}\n      {}«{}»{}",
        printable(&one.name),
        one.reason,
        printable(&example.before),
        printable(&example.name),
        printable(&example.after)
    )
}

/// A file can hold signs that a terminal takes for orders.
fn printable(text: &str) -> String {
    text.replace(char::is_control, " ")
}

fn word(answer: Answer) -> &'static str {
    match answer {
        Answer::Person => "person",
        Answer::Company => "company",
        Answer::Harmless => "harmless",
    }
}

/// Asks about one open word after the other, until the user stops or `input` ends.
fn ask(list: &List, input: &mut dyn BufRead) -> dingo_mask::Result<Vec<Answered>> {
    show_unread(list);
    let count = list.open.len();
    println!(
        "Words that can still be names: {count}. p = person, c = company, h = harmless, Enter = \
         later, q = stop. Your answers are kept when you stop or reach the end."
    );
    let mut answers = Vec::new();
    for (number, one) in (1..).zip(&list.open) {
        println!("\n{number}/{count} {}", about(one));
        let answer = loop {
            print!("      p/c/h> ");
            std::io::stdout().flush()?;
            let mut line = String::new();
            if input.read_line(&mut line)? == 0 {
                println!();
                return Ok(answers);
            }
            match line.trim() {
                "p" => break Some(Answer::Person),
                "c" => break Some(Answer::Company),
                "h" => break Some(Answer::Harmless),
                "q" => return Ok(answers),
                "" => break None,
                word => match Answer::from_word(word) {
                    Some(answer) => break Some(answer),
                    None => println!("      Please type p, c, h or q, or press Enter."),
                },
            }
        };
        answers.extend(answer.map(|answer| Answered {
            name: one.name.clone(),
            answer,
        }));
    }
    Ok(answers)
}

fn show_masked(report: &Report, copy: &Path) -> ExitCode {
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
    if report.written > 0 {
        println!(
            "To see which words in the copy can still be names: dingo-mask names {}",
            copy.display()
        );
    }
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
    if !report.refused.is_empty() {
        println!("NOT copied:");
        for (file, why) in &report.refused {
            println!("  {file}: {why}");
        }
    }
    done(&report.refused)
}

/// `refused` are files with the reason.
fn done(refused: &[(String, String)]) -> ExitCode {
    if refused.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(SOME_REFUSED)
    }
}
