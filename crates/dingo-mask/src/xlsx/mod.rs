use std::collections::BTreeSet;

use crate::rules::Rules;
use crate::turn::{Refusal, Turn};

pub(crate) fn turn(
    _turn: &mut dyn Turn,
    _bytes: &[u8],
    _path: &str,
    _rules: &Rules,
    _unruled: &mut BTreeSet<String>,
) -> Result<Vec<u8>, Refusal> {
    Err(Refusal::new("workbooks are not supported yet"))
}
