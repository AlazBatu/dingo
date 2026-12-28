//! Replaces real names and numbers in csv, xlsx, txt and md files with stable pseudonyms such as
//! `Kişi_014`, and turns them back. An agent works on the masked copy; the encrypted vault that
//! knows both sides stays on this computer.
//!
//! [`mask`] and [`unmask`] turn whole folders. What cannot be masked safely is refused and named in
//! the [`Report`], never copied. No error, report or `Debug` output contains a real value: files
//! are named the way the masked copy names them.
//!
//! [`names::list`] says what the copy still holds that can be a name, and [`names::answer`] keeps
//! what the user says about it for the next [`mask`]. That list and the one of the columns are
//! the things here with real names in them, so they are for the user's eyes and for no log.
//!
//! A program with a screen starts with [`columns::read`], which says what a folder holds. The user
//! says which rows are headers for [`columns::confirm`] and what the columns hold for
//! [`columns::answer`], and both keep it in [`Rules`]. [`chat`] turns the messages of a talk about
//! the copy.

mod alias;
mod apart;
pub mod chat;
pub mod columns;
mod csv;
mod decode;
mod detect;
mod files;
mod fold;
mod folder;
mod key;
pub mod key_store;
mod leak;
pub mod names;
mod number;
mod product;
mod pseudonym;
mod rules;
pub mod suspects;
mod turn;
mod vault;
mod whose;
mod xlsx;

pub use folder::{mask, unmask, Existing, Left, Report, RULES_FILE};
pub use key::{Key, KeySource};
pub use rules::Rules;
pub use vault::{Status, Vault};

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no usable key: {0}")]
    Key(&'static str),
    #[error("there is already a vault here; it was not changed")]
    VaultExists,
    #[error("there is no vault here; make one with dingo-mask init")]
    NoVault,
    #[error("the vault does not open: the key is another one, or the file is damaged")]
    VaultClosed,
    #[error("the rules file cannot be used: {0}")]
    Rules(String),
    /// It says which answer is wrong by its number, because an answer holds a name.
    #[error("no answer was kept: {0}")]
    Answers(String),
    /// The text must not be given to an agent.
    #[error("the text was not masked: {0}")]
    Text(String),
    #[error("{0}")]
    Folder(&'static str),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}
