//! Replaces real names and numbers in csv, xlsx, txt and md files with stable pseudonyms such as
//! `Kişi_014`, and turns them back. An agent works on the masked copy; the encrypted vault that
//! knows both sides stays on this computer.
//!
//! [`mask`] and [`unmask`] turn whole folders. What cannot be masked safely is refused and named in
//! the [`Report`], never copied. No error, report or `Debug` output contains a real value: files
//! are named the way the masked copy names them.

mod alias;
mod apart;
mod csv;
mod decode;
mod detect;
mod files;
mod fold;
mod folder;
mod key;
pub mod key_store;
mod leak;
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
    #[error("{0}")]
    Folder(&'static str),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}
