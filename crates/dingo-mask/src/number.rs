//! Exact decimal numbers, and the secret factor that hides their size.

use std::sync::LazyLock;

use regex::Regex;

/// How a file writes its numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// The raw number in the XML of a workbook.
    Xml,
    /// `1,234.50`
    Dot,
    /// `1.234,50`
    Comma,
}

/// `digits` divided by ten to the power of `decimals`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Decimal {
    digits: i128,
    decimals: u32,
}

/// Hides the size of numbers. It is above 2.5, which lets the rounded product find its way back.
#[derive(Clone, Copy)]
pub struct Factor(i128);

/// Digits after the point of a factor.
const FACTOR_DECIMALS: u32 = 11;
/// Digits that a product has more than its number. They keep ratios and sums right.
const EXTRA: u32 = 4;

impl Factor {
    const LOWEST: u64 = 250_000_000_000;
    const HIGHEST: u64 = 2_500_000_000_000;

    pub fn from_random(random: u64) -> Self {
        Self(i128::from(
            Self::LOWEST + random % (Self::HIGHEST - Self::LOWEST),
        ))
    }

    pub fn stored(self) -> u64 {
        self.0 as u64
    }

    pub fn from_stored(stored: u64) -> Option<Self> {
        (Self::LOWEST..Self::HIGHEST)
            .contains(&stored)
            .then_some(Self(stored.into()))
    }

    /// `number` times the factor, or nothing when `number` is not one that can be turned back.
    pub fn hide(self, number: &str, style: Style) -> Option<String> {
        let (value, grouped) = parse(number, style)?;
        if value.digits == 0 {
            return Some(number.to_owned());
        }
        let product = value.digits.checked_mul(self.0)?;
        let mut digits = rounded_div(product, 10_i128.pow(FACTOR_DECIMALS - EXTRA));
        // A program that saves the file again drops a zero at the end, and with it the place that
        // tells how many digits the number had.
        if digits % 10 == 0 {
            digits += digits.signum();
        }
        let hidden = Decimal {
            digits,
            decimals: value.decimals + EXTRA,
        };
        let shown = write(hidden, style, grouped);
        let back = self.show(&shown, style)?;
        (parse(&back, style)?.0 == value).then_some(shown)
    }

    /// `number` divided by the factor. A product of [`Factor::hide`] gives the exact number back.
    pub fn show(self, number: &str, style: Style) -> Option<String> {
        let (value, grouped) = parse(number, style)?;
        if value.digits == 0 {
            return Some(number.to_owned());
        }
        let decimals = value.decimals.checked_sub(EXTRA);
        let shift = decimals.map_or(FACTOR_DECIMALS, |_| FACTOR_DECIMALS - EXTRA);
        let digits = rounded_div(value.digits.checked_mul(10_i128.pow(shift))?, self.0);
        let shown = Decimal {
            digits,
            decimals: decimals.unwrap_or(value.decimals),
        };
        Some(write(shown, style, grouped))
    }
}

fn rounded_div(value: i128, by: i128) -> i128 {
    let half = by / 2 * value.signum();
    (value + half) / by
}

pub fn is_number(text: &str, style: Style) -> bool {
    parse(text, style).is_some()
}

static PLAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?$").expect("the pattern is constant")
});
static GROUPED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^-?[1-9][0-9]{0,2}(?:,[0-9]{3})+(?:\.[0-9]+)?$").expect("the pattern is constant")
});

/// The number, and whether its thousands are grouped. A form that [`write`] would not repeat, such
/// as `007` or `+5`, is no number.
fn parse(text: &str, style: Style) -> Option<(Decimal, bool)> {
    let swapped;
    let mut text = text;
    let mut exponent = 0;
    match style {
        Style::Dot => {}
        Style::Comma => {
            swapped = swap_separators(text);
            text = &swapped;
        }
        Style::Xml => {
            if let Some((digits, power)) = text.split_once(['E', 'e']) {
                text = digits;
                exponent = power.parse::<i32>().ok()?;
            }
        }
    }
    let grouped = style != Style::Xml && GROUPED.is_match(text);
    if !grouped && !PLAIN.is_match(text) {
        return None;
    }
    let decimals = text.split_once('.').map_or(0, |(_, after)| after.len());
    let digits: String = text.chars().filter(|c| !matches!(c, '.' | ',')).collect();
    let mut digits: i128 = digits.parse().ok()?;
    let mut decimals = i32::try_from(decimals).ok()?.checked_sub(exponent)?;
    if decimals < 0 {
        digits = digits.checked_mul(10_i128.checked_pow(decimals.unsigned_abs())?)?;
        decimals = 0;
    }
    let decimals = u32::try_from(decimals).ok()?;
    (decimals < 400).then_some((Decimal { digits, decimals }, grouped))
}

fn write(value: Decimal, style: Style, grouped: bool) -> String {
    let decimals = value.decimals as usize;
    let digits = format!("{:0>1$}", value.digits.unsigned_abs(), decimals + 1);
    let (whole, part) = digits.split_at(digits.len() - decimals);
    let mut text = String::new();
    if value.digits < 0 {
        text.push('-');
    }
    for (at, digit) in whole.char_indices() {
        if grouped && at > 0 && (whole.len() - at) % 3 == 0 {
            text.push(',');
        }
        text.push(digit);
    }
    if !part.is_empty() {
        text.push('.');
        text.push_str(part);
    }
    match style {
        Style::Comma => swap_separators(&text),
        Style::Dot | Style::Xml => text,
    }
}

fn swap_separators(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '.' => ',',
            ',' => '.',
            other => other,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn factors() -> impl Iterator<Item = Factor> {
        [
            0,
            1,
            999_999_999_999,
            2_249_999_999_999,
            123_456_789_012_345,
        ]
        .into_iter()
        .map(Factor::from_random)
    }

    #[test]
    fn a_hidden_number_comes_back_as_it_was_written() {
        let cases = [
            (Style::Dot, "1"),
            (Style::Dot, "0"),
            (Style::Dot, "0.00"),
            (Style::Dot, "100.50"),
            (Style::Dot, "-0.05"),
            (Style::Dot, "1,234,567.80"),
            (Style::Comma, "1.234,56"),
            (Style::Comma, "1.234"),
            (Style::Comma, "999,9"),
            (Style::Comma, "-12500"),
            (Style::Xml, "1234.5600000000001"),
            (Style::Xml, "98765432109876"),
        ];
        for factor in factors() {
            for (style, number) in cases {
                let hidden = factor.hide(number, style).expect(number);
                assert_eq!(hidden == number, number.starts_with("0"), "{hidden}");
                assert_eq!(factor.show(&hidden, style).as_deref(), Some(number));
            }
            for number in 1..2000 {
                let number = number.to_string();
                let hidden = factor.hide(&number, Style::Xml).unwrap();
                let saved_again = hidden.parse::<f64>().unwrap().to_string();
                assert_eq!(factor.show(&saved_again, Style::Xml), Some(number));
            }
        }
    }

    /// Why the help says that `multiply` does not hide. Whoever sees five masked salaries tries every
    /// amount in cents that the first one can be. Only the real factor and its fractions make all
    /// five whole cents, and the largest one is it. If this fails one day, the help can be changed.
    #[test]
    fn five_salaries_give_the_factor_away() {
        let real = ["31500.00", "42750.00", "58250.00", "33417.37", "47906.81"];
        for factor in factors() {
            let seen = real.map(|number| -> f64 {
                let hidden = factor.hide(number, Style::Dot).unwrap();
                hidden.replace('.', "").parse().unwrap()
            });
            // A product has four digits more than its number, so this is the factor times 10^4.
            let (lowest, highest) = (25_000.0, 250_000.0);
            let fits = |cents: f64| {
                seen[1..].iter().all(|other| {
                    let number = (other * cents / seen[0]).round();
                    (other - number * seen[0] / cents).abs() < 1.5 + 1.5 * number / cents
                })
            };
            let mut cents = (seen[0] / highest).floor();
            while !fits(cents) {
                cents += 1.0;
                assert!(cents < seen[0] / lowest + 1.0, "not found");
            }
            let found = seen.map(|number| format!("{:.2}", number * cents / seen[0] / 100.0));
            assert_eq!(found, real);
        }
    }

    #[test]
    fn excels_powers_of_ten_are_numbers_too() {
        for factor in factors() {
            let hidden = factor.hide("7.0000000000000007E-2", Style::Xml).unwrap();
            assert_eq!(
                factor.show(&hidden, Style::Xml).as_deref(),
                Some("0.070000000000000007")
            );
        }
    }

    #[test]
    fn hidden_numbers_keep_sums_and_ratios() {
        for factor in factors() {
            let hide = |number: &str| -> f64 {
                let hidden = factor.hide(number, Style::Dot).unwrap();
                hidden.parse().unwrap()
            };
            let (small, large, sum) = (hide("12"), hide("30"), hide("42"));
            assert!((small + large - sum).abs() < 0.001);
            assert!((large / small - 2.5).abs() < 0.001);
        }
    }

    #[test]
    fn what_could_not_come_back_is_no_number() {
        for text in [
            "", "007", "+5", ".5", "5.", "1e3", "12 TL", "%5", "1,23", "٣",
        ] {
            assert!(!is_number(text, Style::Dot), "{text}");
        }
        let long = "9".repeat(39);
        assert_eq!(Factor::from_random(7).hide(&long, Style::Dot), None);
    }
}
