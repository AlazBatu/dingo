//! What the user has to say about a real folder, and where the answers are kept: the rules of
//! `dingo-mask`, the vault and a few settings, together in one folder for each real folder.
//!
//! This is the only place that knows how `dingo-mask` finds headers and columns.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use dingo_mask::columns::{self, Column, Columns, Place, Table};
use dingo_mask::names::{self, Answered, List};
use dingo_mask::Rules;
use serde::{Deserialize, Serialize};

use super::{files, Error, Prepared, PrivateWorkspaces, Result};
use crate::trust::write_atomic;

/// What was found in a real folder, and what the user has said about it.
#[derive(Clone)]
pub(super) struct Questions {
    pub columns: Columns,
    /// Tables where everything without an answer stays hidden.
    hidden: BTreeSet<Place>,
}

/// What the user said about a real folder that the rules of `dingo-mask` have no place for.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    hidden: BTreeSet<Place>,
}

impl Questions {
    /// Tables whose header row nobody has confirmed. The row can have data in it, and the agent sees
    /// the headings.
    pub fn unconfirmed(&self) -> impl Iterator<Item = &Table> {
        let tables = self.columns.tables.iter();
        tables.filter(|table| !table.confirmed && !self.hidden.contains(&table.place))
    }

    pub fn open_columns(&self) -> impl Iterator<Item = &Column> {
        self.columns.unanswered().filter(|column| {
            let mut places = column.places.iter();
            places.any(|one| one.answer.is_none() && !self.hidden.contains(&one.place))
        })
    }

    /// Whether the user has said everything about the tables.
    pub fn are_answered(&self) -> bool {
        self.unconfirmed().next().is_none() && self.open_columns().next().is_none()
    }

    /// The one place that says when a session may start: when nothing is open.
    pub fn is_ready(&self, names: &List) -> bool {
        self.are_answered() && names.open.is_empty()
    }

    /// The files that masking does not take, by their real names.
    pub fn not_taken(&self) -> BTreeSet<&String> {
        let refused = self.columns.refused.iter().map(|one| &one.file);
        refused.chain(&self.columns.left_out).collect()
    }

    fn check_table(&self, place: &Place) -> Result<()> {
        let mut tables = self.columns.tables.iter();
        let is_there = tables.any(|table| table.place == *place);
        is_there.then_some(()).ok_or(Error::NoTable)
    }
}

impl PrivateWorkspaces {
    /// Reads the tables below `source`, a real folder or a copy of it.
    pub(super) fn questions(&self, source: &Path, rules: &Rules, vault: &str) -> Result<Questions> {
        Ok(Questions {
            columns: columns::read(source, rules)?,
            hidden: self.settings(vault)?.hidden,
        })
    }

    /// Keeps that the user has seen the [`headings`](Table::headings) of these `tables` and that they
    /// are headings: all of them or none. The agent sees those that the user answers. `folder` is the
    /// real folder, and when one of the rows is not the same there any more, that is an error. Prepare
    /// again before the columns are answered.
    pub fn confirm_headers(
        &self,
        prepared: &Prepared,
        folder: &Path,
        tables: &[Place],
    ) -> Result<()> {
        for place in tables {
            prepared.questions.check_table(place)?;
        }
        self.change_rules(&prepared.vault, |rules| {
            columns::confirm(folder, &prepared.questions.columns, tables, rules)?;
            Ok(())
        })
    }

    /// Keeps that the names of the columns stand in another row of a table, counted from 1. That
    /// confirms nothing: prepare again, show the row, and call
    /// [`confirm_headers`](Self::confirm_headers).
    pub fn choose_header_row(&self, prepared: &Prepared, table: &Place, row: u32) -> Result<()> {
        prepared.questions.check_table(table)?;
        self.change_rules(&prepared.vault, |rules| {
            Ok(rules.set_header_row(table, row)?)
        })
    }

    /// Keeps what the user says about columns, all answers or none. It counts for every session on
    /// the folder from its next [`prepare`](Self::prepare) on.
    pub fn answer_columns(&self, prepared: &Prepared, answers: &[columns::Answer]) -> Result<()> {
        self.change_rules(&prepared.vault, |rules| {
            Ok(columns::answer(
                &prepared.questions.columns,
                answers,
                rules,
            )?)
        })
    }

    /// Keeps that everything without an answer in `tables` stays hidden and is not asked about
    /// again. It is the only answer to a table without a header.
    pub fn leave_hidden(&self, prepared: &Prepared, tables: &[Place]) -> Result<()> {
        for place in tables {
            prepared.questions.check_table(place)?;
        }
        let _lock = self.open_vault(&prepared.vault)?;
        let mut settings = self.settings(&prepared.vault)?;
        settings.hidden.extend(tables.iter().cloned());
        // The error would repeat a name.
        let bytes = serde_json::to_vec(&settings).map_err(|_| Error::Damaged)?;
        Ok(write_atomic(&self.settings_path(&prepared.vault), &bytes)?)
    }

    /// Keeps what the user says about possible names, all answers or none. Gives how many say
    /// something new. The copy has them until the next [`prepare`](Self::prepare).
    pub fn answer_names(&self, prepared: &Prepared, answers: &[Answered]) -> Result<usize> {
        let mut vault = self.open_vault(&prepared.vault)?;
        Ok(names::answer(&prepared.names, answers, &mut vault)?)
    }

    pub(super) fn rules(&self, vault: &str) -> Result<Rules> {
        let path = self.rules_path(vault);
        if !files::is_there(&path) {
            return Ok(Rules::default());
        }
        Ok(Rules::read(&path)?)
    }

    fn change_rules(
        &self,
        vault: &str,
        change: impl FnOnce(&mut Rules) -> Result<()>,
    ) -> Result<()> {
        let _lock = self.open_vault(vault)?;
        let mut rules = self.rules(vault)?;
        change(&mut rules)?;
        Ok(rules.write(&self.rules_path(vault))?)
    }

    fn rules_path(&self, vault: &str) -> PathBuf {
        self.vault_folder(vault).join("rules.toml")
    }

    fn settings_path(&self, vault: &str) -> PathBuf {
        self.vault_folder(vault).join("settings.json")
    }

    fn settings(&self, vault: &str) -> Result<Settings> {
        match fs::read(self.settings_path(vault)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| Error::Damaged),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Settings::default()),
            Err(err) => Err(err.into()),
        }
    }
}
