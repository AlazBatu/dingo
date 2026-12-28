//! A second opinion about the list, for example from a small language model on this computer. It
//! puts the entries in another order and can do nothing else.

use serde::Serialize;

use super::Suspect;

/// What a judge says about one entry, with its certainty from 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Judged {
    Name(f32),
    Word(f32),
}

#[derive(Debug, thiserror::Error)]
#[error("the names could not be sorted: {0}")]
pub struct JudgeError(pub &'static str);

/// Reads the entries with their examples and says what it takes each for, in the same order.
///
/// An implementation works on this computer and sends nothing anywhere.
pub trait Judge {
    fn judge(&mut self, suspects: &[Suspect]) -> Result<Vec<Judged>, JudgeError>;
}

/// Puts what `judge` takes for a name at the top and the rest at the end, the most certain
/// outermost. No entry is lost: a judge that is wrong about a name, as the measured one is about 6
/// of 50, only moves it down. When it fails, the list stays as it is.
pub fn sort_with(judge: &mut dyn Judge, suspects: &mut [Suspect]) -> Result<(), JudgeError> {
    let judged = judge.judge(suspects)?;
    if judged.len() != suspects.len() {
        return Err(JudgeError("the judge left out an entry"));
    }
    for (suspect, judged) in suspects.iter_mut().zip(judged) {
        suspect.judged = Some(judged);
    }
    suspects.sort_by(|a, b| likelihood(b).total_cmp(&likelihood(a)));
    Ok(())
}

fn likelihood(suspect: &Suspect) -> f32 {
    match suspect.judged {
        Some(Judged::Name(certainty)) => certainty,
        Some(Judged::Word(certainty)) => -certainty,
        None => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{list, Harmless};
    use super::*;

    /// Says what the test tells it to say.
    struct Told(Result<Vec<Judged>, JudgeError>);

    impl Judge for Told {
        fn judge(&mut self, _: &[Suspect]) -> Result<Vec<Judged>, JudgeError> {
            std::mem::replace(&mut self.0, Ok(Vec::new()))
        }
    }

    /// The names after the judge, for a list that starts as `Can`, `vestell`, `Kutu`.
    fn sorted(told: Result<Vec<Judged>, JudgeError>) -> (bool, Vec<String>) {
        let text = "Yarın Kutu gelecek. Dün vestell aradı. Teklifi Can Bey onayladı.";
        let mut all = list([text], &[], &Harmless::default());
        let worked = sort_with(&mut Told(told), &mut all).is_ok();
        (worked, all.into_iter().map(|one| one.name).collect())
    }

    #[test]
    fn a_judge_moves_entries_and_loses_none() {
        let told = vec![Judged::Word(0.99), Judged::Name(0.7), Judged::Name(0.9)];
        let (worked, names) = sorted(Ok(told));
        assert!(worked);
        assert_eq!(names, ["Kutu", "vestell", "Can"]);
    }

    #[test]
    fn a_judge_that_fails_changes_nothing() {
        for told in [Err(JudgeError("no model")), Ok(vec![Judged::Word(1.0)])] {
            let (worked, names) = sorted(told);
            assert!(!worked);
            assert_eq!(names, ["Can", "vestell", "Kutu"]);
        }
    }
}
