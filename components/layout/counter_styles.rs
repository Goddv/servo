/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! How the values of counters are written.
//! <https://drafts.csswg.org/css-counter-styles-3/>

use std::ops::RangeInclusive;

use style::counter_style::{CounterStyle, Symbol, SymbolsType};
use stylo_atoms::{Atom, atom};

/// Longer representations use the fallback style, which the specification allows from this
/// number of characters on.
const LONGEST_REPRESENTATION: usize = 60;

const ROMAN: &[(i32, &str)] = &[
    (1000, "M"),
    (900, "CM"),
    (500, "D"),
    (400, "CD"),
    (100, "C"),
    (90, "XC"),
    (50, "L"),
    (40, "XL"),
    (10, "X"),
    (9, "IX"),
    (5, "V"),
    (4, "IV"),
    (1, "I"),
];

/// 15 and 16 are not written as 10 + 5 and 10 + 6, which would resemble the name of God. The three
/// numbers after them are listed as well, so that they are not written as 16 + 1 and so on.
#[rustfmt::skip]
const HEBREW: &[(i32, &str)] = &[
    (10000, "י׳"), (9000, "ט׳"), (8000, "ח׳"), (7000, "ז׳"), (6000, "ו׳"),
    (5000, "ה׳"), (4000, "ד׳"), (3000, "ג׳"), (2000, "ב׳"), (1000, "א׳"),
    (400, "ת"), (300, "ש"), (200, "ר"), (100, "ק"),
    (90, "צ"), (80, "פ"), (70, "ע"), (60, "ס"), (50, "נ"), (40, "מ"), (30, "ל"), (20, "כ"),
    (19, "יט"), (18, "יח"), (17, "יז"), (16, "טז"), (15, "טו"), (10, "י"),
    (9, "ט"), (8, "ח"), (7, "ז"), (6, "ו"), (5, "ה"), (4, "ד"), (3, "ג"), (2, "ב"), (1, "א"),
];

/// <https://drafts.csswg.org/css-counter-styles-3/#generate-a-counter>
pub(crate) fn generate_counter_representation(counter_style: &CounterStyle, value: i32) -> String {
    match counter_style {
        CounterStyle::None | CounterStyle::String(_) => unreachable!("Invalid counter style"),
        CounterStyle::Name(name) => predefined(&name.0, value),
        CounterStyle::Symbols { ty, symbols } => {
            let symbols: Vec<&str> = symbols.0.iter().map(symbol_to_string).collect();
            match ty {
                SymbolsType::Cyclic => Some(cyclic(&symbols, value)),
                SymbolsType::Numeric => Some(numeric(&symbols, value)),
                SymbolsType::Alphabetic => alphabetic(&symbols, value),
                SymbolsType::Symbolic => symbolic(&symbols, value),
                SymbolsType::Fixed => fixed(&symbols, value),
            }
        },
    }
    .unwrap_or_else(|| value.to_string())
}

fn symbol_to_string(symbol: &Symbol) -> &str {
    match symbol {
        Symbol::String(string) => string,
        Symbol::Ident(ident) => &ident.0,
    }
}

/// The representation in one of the styles that every page can use, or `None` if the style
/// doesn't exist or has none for this value.
fn predefined(name: &Atom, value: i32) -> Option<String> {
    match *name {
        atom!("disc") => Some("•".into()),
        atom!("circle") => Some("◦".into()),
        atom!("square") => Some("▪".into()),
        atom!("disclosure-open") => Some("▾".into()),
        // TODO: Use U+25C2 "◂" depending on the direction.
        atom!("disclosure-closed") => Some("▸".into()),

        atom!("decimal-leading-zero") => Some(format!("{value:02}")),
        atom!("arabic-indic") => Some(decimal_from('\u{660}', value)), // ٠
        atom!("bengali") => Some(decimal_from('\u{9E6}', value)),      // ০
        atom!("cambodian") | atom!("khmer") => Some(decimal_from('\u{17E0}', value)), // ០
        atom!("devanagari") => Some(decimal_from('\u{966}', value)),   // ०
        atom!("gujarati") => Some(decimal_from('\u{AE6}', value)),     // ૦
        atom!("gurmukhi") => Some(decimal_from('\u{A66}', value)),     // ੦
        atom!("kannada") => Some(decimal_from('\u{CE6}', value)),      // ೦
        atom!("lao") => Some(decimal_from('\u{ED0}', value)),          // ໐
        atom!("malayalam") => Some(decimal_from('\u{D66}', value)),    // ൦
        atom!("mongolian") => Some(decimal_from('\u{1810}', value)),   // ᠐
        atom!("myanmar") => Some(decimal_from('\u{1040}', value)),     // ၀
        atom!("oriya") => Some(decimal_from('\u{B66}', value)),        // ୦
        atom!("persian") => Some(decimal_from('\u{6F0}', value)),      // ۰
        atom!("tamil") => Some(decimal_from('\u{BE6}', value)),        // ௦
        atom!("telugu") => Some(decimal_from('\u{C66}', value)),       // ౦
        atom!("thai") => Some(decimal_from('\u{E50}', value)),         // ๐
        atom!("tibetan") => Some(decimal_from('\u{F20}', value)),      // ༠
        atom!("cjk-decimal") => cjk_decimal(value),

        atom!("lower-alpha") | atom!("lower-latin") => {
            alphabetic(&characters("abcdefghijklmnopqrstuvwxyz"), value)
        },
        atom!("upper-alpha") | atom!("upper-latin") => {
            alphabetic(&characters("ABCDEFGHIJKLMNOPQRSTUVWXYZ"), value)
        },
        atom!("lower-greek") => alphabetic(&characters("αβγδεζηθικλμνξοπρστυφχψω"), value),
        atom!("hiragana") => alphabetic(
            &characters(
                "あいうえおかきくけこさしすせそたちつてとなにぬねのはひふへほまみむめもやゆよらりるれろわゐゑをん",
            ),
            value,
        ),
        atom!("hiragana-iroha") => alphabetic(
            &characters(
                "いろはにほへとちりぬるをわかよたれそつねならむうゐのおくやまけふこえてあさきゆめみしゑひもせす",
            ),
            value,
        ),
        atom!("katakana") => alphabetic(
            &characters(
                "アイウエオカキクケコサシスセソタチツテトナニヌネノハヒフヘホマミムメモヤユヨラリルレロワヰヱヲン",
            ),
            value,
        ),
        atom!("katakana-iroha") => alphabetic(
            &characters(
                "イロハニホヘトチリヌルヲワカヨタレソツネナラムウヰノオクヤマケフコエテアサキユメミシヱヒモセス",
            ),
            value,
        ),

        atom!("upper-roman") => additive(ROMAN, 1..=3999, value),
        atom!("lower-roman") => additive(ROMAN, 1..=3999, value).map(|roman| roman.to_lowercase()),
        atom!("hebrew") => additive(HEBREW, 1..=10999, value),
        atom!("armenian") | atom!("upper-armenian") => {
            letter_for_each_digit("ԱԲԳԴԵԶԷԸԹԺԻԼԽԾԿՀՁՂՃՄՅՆՇՈՉՊՋՌՍՎՏՐՑՒՓՔ", value)
        },
        atom!("lower-armenian") => {
            letter_for_each_digit("աբգդեզէըթժիլխծկհձղճմյնշոչպջռսվտրցւփք", value)
        },
        atom!("georgian") => letter_for_each_digit("აბგდევზჱთიკლმნჲოპჟრსტჳფქღყშჩცძწჭხჴჯჰჵ", value),
        atom!("ethiopic-numeric") => ethiopic(value),

        atom!("cjk-earthly-branch") => {
            fixed(&characters("子丑寅卯辰巳午未申酉戌亥"), value).or_else(|| cjk_decimal(value))
        },
        atom!("cjk-heavenly-stem") => {
            fixed(&characters("甲乙丙丁戊己庚辛壬癸"), value).or_else(|| cjk_decimal(value))
        },
        atom!("japanese-informal") => {
            Longhand::Informal.write("〇一二三四五六七八九", "十百千", "マイナス", value)
        },
        atom!("japanese-formal") => {
            Longhand::Formal.write("零壱弐参四伍六七八九", "拾百阡", "マイナス", value)
        },
        atom!("korean-hangul-formal") => {
            Longhand::Formal.write("영일이삼사오육칠팔구", "십백천", "마이너스 ", value)
        },
        atom!("korean-hanja-informal") => {
            Longhand::Informal.write("零一二三四五六七八九", "十百千", "마이너스 ", value)
        },
        atom!("korean-hanja-formal") => {
            Longhand::Formal.write("零壹貳參四五六七八九", "拾百仟", "마이너스 ", value)
        },
        atom!("simp-chinese-informal") => {
            Longhand::ChineseInformal.write("零一二三四五六七八九", "十百千", "负", value)
        },
        atom!("simp-chinese-formal") => {
            Longhand::ChineseFormal.write("零壹贰叁肆伍陆柒捌玖", "拾佰仟", "负", value)
        },
        atom!("trad-chinese-informal") | atom!("cjk-ideographic") => {
            Longhand::ChineseInformal.write("零一二三四五六七八九", "十百千", "負", value)
        },
        atom!("trad-chinese-formal") => {
            Longhand::ChineseFormal.write("零壹貳參肆伍陸柒捌玖", "拾佰仟", "負", value)
        },
        _ => None,
    }
}

fn characters(text: &str) -> Vec<&str> {
    text.split("")
        .filter(|character| !character.is_empty())
        .collect()
}

/// Write a decimal number with the ten digits that follow each other in Unicode from `zero` on.
fn decimal_from(zero: char, value: i32) -> String {
    value
        .to_string()
        .chars()
        .map(|character| {
            character
                .to_digit(10)
                .and_then(|digit| char::from_u32(zero as u32 + digit))
                .unwrap_or(character)
        })
        .collect()
}

fn cjk_decimal(value: i32) -> Option<String> {
    (value >= 0).then(|| numeric(&characters("〇一二三四五六七八九"), value))
}

/// <https://drafts.csswg.org/css-counter-styles-3/#cyclic-system>
fn cyclic(symbols: &[&str], value: i32) -> String {
    let index = (i64::from(value) - 1).rem_euclid(symbols.len() as i64);
    symbols[index as usize].to_owned()
}

/// <https://drafts.csswg.org/css-counter-styles-3/#fixed-system>
fn fixed(symbols: &[&str], value: i32) -> Option<String> {
    let index = usize::try_from(value).ok()?.checked_sub(1)?;
    symbols.get(index).map(|&symbol| symbol.to_owned())
}

/// <https://drafts.csswg.org/css-counter-styles-3/#symbolic-system>
fn symbolic(symbols: &[&str], value: i32) -> Option<String> {
    let index = usize::try_from(value).ok()?.checked_sub(1)?;
    let symbol = symbols[index % symbols.len()];
    let repetitions = index / symbols.len() + 1;
    (symbol.chars().count() * repetitions <= LONGEST_REPRESENTATION)
        .then(|| symbol.repeat(repetitions))
}

/// <https://drafts.csswg.org/css-counter-styles-3/#alphabetic-system>
fn alphabetic(symbols: &[&str], value: i32) -> Option<String> {
    let mut remaining = usize::try_from(value).ok().filter(|value| *value > 0)?;
    let mut letters = Vec::new();
    while remaining > 0 {
        remaining -= 1;
        letters.push(symbols[remaining % symbols.len()]);
        remaining /= symbols.len();
    }
    Some(letters.into_iter().rev().collect())
}

/// <https://drafts.csswg.org/css-counter-styles-3/#numeric-system>
fn numeric(symbols: &[&str], value: i32) -> String {
    let mut remaining = value.unsigned_abs() as usize;
    let mut digits = Vec::new();
    while remaining > 0 || digits.is_empty() {
        digits.push(symbols[remaining % symbols.len()]);
        remaining /= symbols.len();
    }
    if value < 0 {
        digits.push("-");
    }
    digits.into_iter().rev().collect()
}

/// <https://drafts.csswg.org/css-counter-styles-3/#additive-system>
fn additive(symbols: &[(i32, &str)], range: RangeInclusive<i32>, value: i32) -> Option<String> {
    let mut remaining = Some(value).filter(|value| range.contains(value))?;
    let mut representation = String::new();
    for (weight, symbol) in symbols {
        while remaining >= *weight {
            representation.push_str(symbol);
            remaining -= weight;
        }
    }
    Some(representation)
}

/// Additive styles with one letter for each of 1 to 9, then 10 to 90, 100 to 900 and so on, up
/// to the last letter.
fn letter_for_each_digit(letters: &str, value: i32) -> Option<String> {
    let mut remaining = usize::try_from(value).ok().filter(|value| *value > 0)?;
    let mut representation = Vec::new();
    for place in 0.. {
        let digit = remaining % 10;
        if digit > 0 {
            representation.push(letters.chars().nth(place * 9 + digit - 1)?);
        }
        remaining /= 10;
        if remaining == 0 {
            break;
        }
    }
    Some(representation.into_iter().rev().collect())
}

/// <https://drafts.csswg.org/css-counter-styles-3/#ethiopic-numeric-counter-style>
fn ethiopic(value: i32) -> Option<String> {
    let mut remaining = u32::try_from(value).ok().filter(|value| *value > 0)?;
    let mut groups = Vec::new();
    while remaining > 0 {
        groups.push(remaining % 100);
        remaining /= 100;
    }

    let mut representation = String::new();
    for (index, &group) in groups.iter().enumerate().rev() {
        let is_odd = index % 2 == 1;
        let leaves_out_one = index > 0 && (is_odd || index + 1 == groups.len());
        if group != 1 || !leaves_out_one {
            let tens = (group / 10 > 0).then(|| char::from_u32(0x1371 + group / 10));
            let ones = (group % 10 > 0).then(|| char::from_u32(0x1368 + group % 10));
            representation.extend([tens, ones].into_iter().flatten().flatten());
        }
        if is_odd && group > 0 {
            representation.push('፻');
        } else if !is_odd && index > 0 {
            representation.push('፼');
        }
    }
    Some(representation)
}

/// Chinese, Japanese and Korean styles that write numbers the way they are spoken, with a unit
/// after each digit.
/// <https://drafts.csswg.org/css-counter-styles-3/#complex-cjk>
#[derive(Clone, Copy, PartialEq)]
enum Longhand {
    Formal,
    /// Leaves out the digit one before a unit.
    Informal,
    /// Writes the zeros between other digits as a single one.
    ChineseFormal,
    /// Also leaves out the digit one of the numbers from 10 to 19.
    ChineseInformal,
}

impl Longhand {
    fn write(self, digits: &str, units: &str, negative: &str, value: i32) -> Option<String> {
        if !(-9999..=9999).contains(&value) {
            return cjk_decimal(value);
        }
        let digits: Vec<char> = digits.chars().collect();
        if value == 0 {
            return Some(digits[0].into());
        }

        let mut representation = String::from(if value < 0 { negative } else { "" });
        let value = value.unsigned_abs() as usize;
        let mut follows_digit = false;
        let mut follows_zero = false;
        let units = units.chars().rev().map(Some).chain([None]);
        for (place, unit) in [1000, 100, 10, 1].into_iter().zip(units) {
            let digit = value / place % 10;
            if digit == 0 {
                follows_zero = follows_digit;
                continue;
            }
            if follows_zero && matches!(self, Self::ChineseFormal | Self::ChineseInformal) {
                representation.push(digits[0]);
            }
            let leaves_out_one = unit.is_some()
                && match self {
                    Self::Formal | Self::ChineseFormal => false,
                    Self::Informal => true,
                    Self::ChineseInformal => value < 20,
                };
            if digit != 1 || !leaves_out_one {
                representation.push(digits[digit]);
            }
            representation.extend(unit);
            follows_digit = true;
            follows_zero = false;
        }
        Some(representation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn check(name: &str, expected: &[(i32, &str)]) {
        for (value, expected) in expected {
            let style = CounterStyle::Name(style::values::CustomIdent(Atom::from(name)));
            let representation = generate_counter_representation(&style, *value);
            assert_eq!(representation, *expected, "{value} in {name}");
        }
    }

    #[test]
    fn numbers() {
        check(
            "decimal",
            &[(0, "0"), (10, "10"), (i32::MIN, "-2147483648")],
        );
        check(
            "decimal-leading-zero",
            &[(0, "00"), (7, "07"), (100, "100"), (-1, "-1")],
        );
        check("arabic-indic", &[(0, "٠"), (1984, "١٩٨٤"), (-5, "-٥")]);
        check("tibetan", &[(1234567890, "༡༢༣༤༥༦༧༨༩༠")]);
        check("cjk-decimal", &[(0, "〇"), (2026, "二〇二六"), (-1, "-1")]);
        check("no-such-style", &[(3, "3")]);
    }

    #[test]
    fn letters() {
        check(
            "lower-alpha",
            &[
                (1, "a"),
                (26, "z"),
                (27, "aa"),
                (28, "ab"),
                (52, "az"),
                (53, "ba"),
                (703, "aaa"),
            ],
        );
        check("upper-latin", &[(26, "Z"), (0, "0"), (-3, "-3")]);
        check(
            "lower-greek",
            &[(17, "ρ"), (18, "σ"), (24, "ω"), (25, "αα")],
        );
        check("hiragana", &[(1, "あ"), (48, "ん"), (49, "ああ")]);
        check("hiragana-iroha", &[(1, "い"), (47, "す"), (48, "いい")]);
        check("katakana", &[(1, "ア"), (48, "ン"), (49, "アア")]);
        check("katakana-iroha", &[(1, "イ"), (47, "ス"), (48, "イイ")]);
    }

    #[test]
    fn sums() {
        check(
            "upper-roman",
            &[
                (4, "IV"),
                (1994, "MCMXCIV"),
                (3999, "MMMCMXCIX"),
                (4000, "4000"),
            ],
        );
        check("lower-roman", &[(8, "viii"), (49, "xlix"), (0, "0")]);
        check(
            "hebrew",
            &[
                (15, "טו"),
                (16, "טז"),
                (17, "יז"),
                (119, "קיט"),
                (999, "תתקצט"),
                (10999, "י׳תתקצט"),
            ],
        );
        check("hebrew", &[(1000, "א׳"), (11000, "11000")]);
        check(
            "armenian",
            &[(1, "Ա"), (1996, "ՌՋՂԶ"), (9999, "ՔՋՂԹ"), (10000, "10000")],
        );
        check("lower-armenian", &[(1996, "ռջղզ")]);
        check(
            "georgian",
            &[
                (8, "ჱ"),
                (60, "ჲ"),
                (400, "ჳ"),
                (500, "ფ"),
                (7000, "ჴ"),
                (19999, "ჵჰშჟთ"),
                (20000, "20000"),
            ],
        );
        check(
            "ethiopic-numeric",
            &[(1, "፩"), (10, "፲"), (100, "፻"), (101, "፻፩"), (10000, "፼")],
        );
        check(
            "ethiopic-numeric",
            &[(78010092, "፸፰፻፩፼፺፪"), (780010092, "፯፼፹፻፩፼፺፪"), (0, "0")],
        );
    }

    #[test]
    fn east_asian() {
        // The table in the specification, followed by a negative and an unsupported value.
        const VALUES: [i32; 12] = [0, 1, 2, 3, 10, 11, 99, 100, 101, 6001, -12, 10000];
        #[rustfmt::skip]
        let rows = [
            ("japanese-informal", "〇 一 二 三 十 十一 九十九 百 百一 六千一 マイナス十二 一〇〇〇〇"),
            ("japanese-formal", "零 壱 弐 参 壱拾 壱拾壱 九拾九 壱百 壱百壱 六阡壱 マイナス壱拾弐 一〇〇〇〇"),
            ("korean-hangul-formal", "영 일 이 삼 일십 일십일 구십구 일백 일백일 육천일 마이너스_일십이 一〇〇〇〇"),
            ("korean-hanja-informal", "零 一 二 三 十 十一 九十九 百 百一 六千一 마이너스_十二 一〇〇〇〇"),
            ("korean-hanja-formal", "零 壹 貳 參 壹拾 壹拾壹 九拾九 壹百 壹百壹 六仟壹 마이너스_壹拾貳 一〇〇〇〇"),
            ("simp-chinese-informal", "零 一 二 三 十 十一 九十九 一百 一百零一 六千零一 负十二 一〇〇〇〇"),
            ("simp-chinese-formal", "零 壹 贰 叁 壹拾 壹拾壹 玖拾玖 壹佰 壹佰零壹 陆仟零壹 负壹拾贰 一〇〇〇〇"),
            ("trad-chinese-informal", "零 一 二 三 十 十一 九十九 一百 一百零一 六千零一 負十二 一〇〇〇〇"),
            ("trad-chinese-formal", "零 壹 貳 參 壹拾 壹拾壹 玖拾玖 壹佰 壹佰零壹 陸仟零壹 負壹拾貳 一〇〇〇〇"),
        ];
        for (name, row) in rows {
            let row: Vec<String> = row.split(' ').map(|text| text.replace('_', " ")).collect();
            let expected: Vec<_> = VALUES
                .into_iter()
                .zip(row.iter().map(|text| &**text))
                .collect();
            assert_eq!(expected.len(), VALUES.len());
            check(name, &expected);
        }
        check(
            "cjk-ideographic",
            &[(110, "一百一十"), (111, "一百一十一"), (1010, "一千零一十")],
        );
        check(
            "cjk-earthly-branch",
            &[(1, "子"), (12, "亥"), (13, "一三"), (0, "〇")],
        );
        check("cjk-heavenly-stem", &[(1, "甲"), (10, "癸"), (11, "一一")]);
    }

    #[test]
    fn listed_symbols() {
        let symbols = ["*", "†"];
        assert_eq!(
            [0, 1, 2, 3].map(|value| cyclic(&symbols, value)),
            ["†", "*", "†", "*"]
        );
        assert_eq!(cyclic(&symbols, i32::MIN), "†");
        assert_eq!(numeric(&symbols, -5), "-†*†");
        assert_eq!(fixed(&symbols, 2).as_deref(), Some("†"));
        assert_eq!([0, 3].map(|value| fixed(&symbols, value)), [None, None]);
        assert_eq!(symbolic(&symbols, 5).as_deref(), Some("***"));
        assert_eq!(
            [0, i32::MAX].map(|value| symbolic(&symbols, value)),
            [None, None]
        );
        assert_eq!(alphabetic(&symbols, 3).as_deref(), Some("**"));
    }
}
