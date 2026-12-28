//! What the shared factor of the `multiply` columns does not survive: a formula that multiplies two
//! hidden numbers has the factor twice, and one that divides them shows the real ratio.

use crate::fold;

/// The start of words that name a quantity, a ratio or a rate, folded.
const COUNTED: [&str; 22] = [
    "adet", "aded", "miktar", "oran", "yuzde", "kur", "kuru", "kg", "kilo", "ton", "gram", "litre",
    "metre", "koli", "palet", "gun", "saat", "qty", "quantity", "count", "rate", "ratio",
];

/// Whether a column with this name holds quantities or ratios, which must not be multiplied.
pub fn is_counted(header: &str) -> bool {
    let words = fold::words(header);
    header.contains('%') || words.iter().any(|word| is_one_of(&COUNTED, &word.folded))
}

/// Whether a folded word of a heading is one of `known`, or one of them with a usual ending.
pub fn is_one_of(known: &[&str], word: &str) -> bool {
    known.iter().any(|known| {
        let rest = word.strip_prefix(known);
        rest.is_some_and(|rest| ["", "i", "u", "si", "ler", "lar", "leri", "lari"].contains(&rest))
    })
}

/// Whether `formula` multiplies or divides two hidden numbers. `is_hidden` tells it for a place
/// such as `'Satış 1'!$C$2:C9` or `Tablo1[@Tutar]`.
pub fn crosses(formula: &str, is_hidden: &dyn Fn(&str) -> bool) -> bool {
    let mut reader = Reader {
        rest: formula,
        is_hidden,
        crosses: false,
    };
    while !reader.rest.is_empty() {
        reader.sum();
        // A sign that closes nothing.
        reader.skip();
    }
    reader.crosses
}

struct Reader<'a> {
    rest: &'a str,
    is_hidden: &'a dyn Fn(&str) -> bool,
    crosses: bool,
}

impl<'a> Reader<'a> {
    fn skip(&mut self) {
        let mut chars = self.rest.chars();
        chars.next();
        self.rest = chars.as_str();
    }

    fn take(&mut self, sign: char) -> bool {
        self.rest = self.rest.trim_start();
        let found = self.rest.strip_prefix(sign);
        self.rest = found.unwrap_or(self.rest);
        found.is_some()
    }

    /// Products with other signs between them, up to a `,`, a `;` or a `)`. Tells whether the
    /// result is hidden.
    fn sum(&mut self) -> bool {
        let mut hidden = false;
        loop {
            hidden |= self.product();
            self.rest = self.rest.trim_start();
            if self.rest.is_empty() || self.rest.starts_with([',', ';', ')', '}']) {
                return hidden;
            }
            self.skip();
        }
    }

    fn product(&mut self) -> bool {
        let mut hidden = false;
        loop {
            while self.take('-') || self.take('+') {}
            let factor = self.factor();
            self.crosses |= hidden && factor;
            hidden |= factor;
            if self.take('^') {
                self.crosses |= factor;
                self.factor();
            }
            while self.take('%') {}
            if !(self.take('*') || self.take('/')) {
                return hidden;
            }
        }
    }

    fn factor(&mut self) -> bool {
        self.rest = self.rest.trim_start();
        if let Some(rest) = self.rest.strip_prefix('"') {
            let end = rest.find('"').map_or(rest.len(), |at| at + 1);
            self.rest = &rest[end..];
            return false;
        }
        let name = self.name();
        if self.rest.starts_with('(') {
            return self.call(name);
        }
        !name.is_empty() && (self.is_hidden)(name)
    }

    /// A number, a name or a place, with the sheet, the table and the columns that belong to it.
    fn name(&mut self) -> &'a str {
        let (mut quoted, mut depth) = (false, 0);
        let end = self.rest.find(|c: char| {
            match c {
                '\'' if depth == 0 => quoted = !quoted,
                '[' if !quoted => depth += 1,
                ']' if !quoted => {
                    depth -= 1;
                    return false;
                }
                _ => {}
            }
            let inside = quoted || depth > 0 || c == '\'';
            !inside
                && !c.is_alphanumeric()
                && !matches!(c, '_' | '.' | '$' | '!' | ':' | '\\' | '#')
        });
        let (name, rest) = self.rest.split_at(end.unwrap_or(self.rest.len()));
        self.rest = rest;
        name
    }

    fn call(&mut self, name: &str) -> bool {
        self.skip();
        let mut hidden = Vec::new();
        loop {
            hidden.push(self.sum());
            if !(self.take(',') || self.take(';')) {
                break;
            }
        }
        self.take(')');
        let name = name.to_ascii_uppercase();
        let count = hidden.iter().filter(|hidden| **hidden).count();
        match name.as_str() {
            // How many there are, and which one it is, does not depend on the factor.
            "COUNT" | "COUNTA" | "COUNTIF" | "COUNTIFS" | "MATCH" | "ROW" | "RANK" => false,
            // The condition is not part of the result.
            "IF" | "IFS" => hidden.iter().skip(1).any(|hidden| *hidden),
            "SUMPRODUCT" | "PRODUCT" | "MMULT" | "QUOTIENT" | "POWER" => {
                self.crosses |= count > 1 || name == "POWER" && hidden[0];
                count > 0
            }
            _ => count > 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_hidden_numbers_in_one_product_are_found() {
        // The columns C and D and `Tutar` are hidden.
        let is_hidden = |place: &str| {
            let place = place
                .rsplit('!')
                .next()
                .unwrap_or(place)
                .trim_start_matches('$');
            place.starts_with(['C', 'D']) || place.contains("Tutar")
        };
        for formula in [
            "C2*D2",
            "C2 / D2",
            "$C$2*1.2*D2",
            "SUM(C2:C9)/SUM(D2:D9)",
            "ROUND((C2+5)*-D2,2)",
            "SUMPRODUCT(C2:C9,D2:D9)",
            "SUMPRODUCT(C2:C9*D2:D9)",
            "'Satış, 1'!C2/'Satış 2'!D3",
            "[@Tutar]/D2",
            "Tablo1[[#This Row],[Tutar]]*C2",
            "C2^2",
            "IF(A1>0,C2*D2,0)",
            "A1+(C2-D2)/C2",
        ] {
            assert!(crosses(formula, &is_hidden), "{formula}");
        }
        for formula in [
            "C2+D2",
            "C2*1.2",
            "C2*E2",
            "SUM(C2:C9)-D2",
            "C2/COUNT(C2:C9)",
            "IF(C2>D2,1,2)*C2",
            "E2*F2",
            "\"C2*D2\"&C2",
            "((C2)",
            ")*C2",
            "'a",
            "[",
        ] {
            assert!(!crosses(formula, &is_hidden), "{formula}");
        }
    }

    #[test]
    fn names_of_quantities_and_ratios_are_known() {
        for header in [
            "Adet",
            "Sipariş Adedi",
            "MİKTAR",
            "Miktarı",
            "KDV %",
            "Oranı",
            "Döviz Kuru",
            "Qty",
        ] {
            assert!(is_counted(header), "{header}");
        }
        for header in [
            "Tutar",
            "Kurum",
            "Maaş",
            "Tonaj Bedeli",
            "Günlük Ciro",
            "Fiyat",
        ] {
            assert!(!is_counted(header), "{header}");
        }
    }
}
