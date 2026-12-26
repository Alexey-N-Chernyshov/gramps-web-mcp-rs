// Copyright 2026 Alexey Chernyshov
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The matching logic behind `find_duplicates`, with no I/O: name folding, a phonetic key,
//! an edit distance, first-name set comparison, date comparison, and the scoring that turns
//! them into a score with plain-word reasons. Everything here is a pure function of its
//! arguments, so it is unit-tested without a Gramps Web server.

use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

/// Surname particles dropped before comparing ("de Launay" is compared as "Launay", and also
/// as "Delaunay": see [`Surname::parse`]). Articles such as "le"/"la" are not here on purpose:
/// they are glued to the name instead, so that "Le Roy" and "Leroy" compare equal.
const PARTICLES: &[&str] = &[
    "d", "de", "du", "des", "van", "von", "der", "den", "ter", "ten", "zu", "zur", "di", "da",
    "del", "della", "dos", "das", "of", "af", "av",
];

/// A person scoring below this is not reported.
pub const MIN_SCORE: i32 = 20;

/// Lowest name score ([`score_names`]) at which a parent or spouse counts as "the same name".
const RELATIVE_NAME_MIN: i32 = 44;

/// Lowest name score at which a parent or spouse counts as matching on the one part of the
/// name that could be compared (a lone word was given, or the tree lacks the other part).
const RELATIVE_PART_MIN: i32 = 21;

/// Points from [`score_relative`] from which a parent or spouse "agrees".
pub const RELATIVE_AGREES: i32 = 18;

/// What a first name that plainly differs costs, when the surname matched.
const FIRST_NAMES_DIFFER: i32 = -25;

/// A person whose first names differ never scores above this without a matching spouse:
/// brothers, sisters and twins share a surname, parents and sometimes a birth date.
const OTHER_FIRST_NAME_CAP: i32 = 50;

/// Words of a compound surname that mean nothing alone.
const NOT_A_PART: &[&str] = &["saint", "sainte", "dite"];

/// Lowercases `text`, strips accents and turns everything that is not a letter or a digit
/// (hyphens, apostrophes, periods, ...) into a space. Letters of non-Latin scripts are kept.
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.nfd() {
        if is_combining_mark(c) {
            continue;
        }
        // Letters that carry no combining mark, so NFD leaves them alone.
        match c {
            'ß' => out.push_str("ss"),
            'æ' | 'Æ' => out.push_str("ae"),
            'œ' | 'Œ' => out.push_str("oe"),
            'ø' | 'Ø' => out.push('o'),
            'ł' | 'Ł' => out.push('l'),
            'đ' | 'Đ' => out.push('d'),
            c if c.is_alphanumeric() => out.extend(c.to_lowercase()),
            _ => out.push(' '),
        }
    }
    out
}

/// Collapses doubled letters: "dorvall" → "dorval".
pub fn squash(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    let mut last = None;
    for c in word.chars() {
        if last != Some(c) {
            out.push(c);
        }
        last = Some(c);
    }
    out
}

/// A phonetic key for a folded word, so that spellings a clerk would write for the same
/// sound compare equal: s/z, i/y, c/k/qu, ph/f, silent h, nasal vowels (ain/ein/in, an/en,
/// on/om) and silent endings (final e, s, x, t, d). Unlike Soundex it does not keep the
/// first letter, and it is tuned for French spelling rather than English. Only the key's
/// equality (or closeness) matters: it is not meant to be read. Non-Latin letters pass
/// through unchanged.
pub fn sound_key(word: &str) -> String {
    let w: Vec<char> = squash(word).chars().collect();
    let soft = |c: Option<&char>| matches!(c, Some('e' | 'i' | 'y'));

    // 1. One spelling per consonant sound. 'C' stands for "ch", the only uppercase letter.
    let mut consonants: Vec<char> = Vec::with_capacity(w.len());
    let mut i = 0;
    while i < w.len() {
        let next = w.get(i + 1);
        let (sound, used) = match w[i] {
            'p' if next == Some(&'h') => (Some('f'), 2),
            'c' if next == Some(&'h') && w.get(i + 2) == Some(&'r') => (Some('k'), 2),
            'c' if next == Some(&'h') => (Some('C'), 2),
            'c' if next == Some(&'k') => (Some('k'), 2),
            'q' if next == Some(&'u') => (Some('k'), 2),
            'q' => (Some('k'), 1),
            'c' if soft(next) => (Some('s'), 1),
            'c' => (Some('k'), 1),
            'g' if next == Some(&'u') && soft(w.get(i + 2)) => (Some('g'), 2),
            'g' if soft(next) => (Some('j'), 1),
            'z' => (Some('s'), 1),
            'y' => (Some('i'), 1),
            'w' => (Some('v'), 1),
            'h' => (None, 1),
            c => (Some(c), 1),
        };
        consonants.extend(sound);
        i += used;
    }
    let w: Vec<char> = squash(&consonants.iter().collect::<String>())
        .chars()
        .collect();

    // 2. Nasal vowels become digits, so that "ain" and "in" are one sound. A vowel
    // followed by n/m is only nasal before a consonant or at the end ("Martin", not
    // "Martine").
    let is_vowel = |c: &char| matches!(c, 'a' | 'e' | 'i' | 'o' | 'u');
    let closes_nasal = |c: Option<&char>| c.is_none_or(|c| !is_vowel(c) && *c != 'n' && *c != 'm');
    let is_nm = |c: Option<&char>| matches!(c, Some('n' | 'm'));
    let mut nasals: Vec<char> = Vec::with_capacity(w.len());
    let mut i = 0;
    while i < w.len() {
        let c = w[i];
        if matches!(c, 'a' | 'e')
            && w.get(i + 1) == Some(&'i')
            && is_nm(w.get(i + 2))
            && closes_nasal(w.get(i + 3))
        {
            nasals.push('1');
            i += 3;
        } else if is_vowel(&c) && is_nm(w.get(i + 1)) && closes_nasal(w.get(i + 2)) {
            nasals.push(match c {
                'i' => '1',
                'a' | 'e' => '2',
                'o' => '3',
                _ => '4',
            });
            i += 2;
        } else {
            nasals.push(c);
            i += 1;
        }
    }

    // 3. Vowel groups that sound like a single vowel.
    let mut key: Vec<char> = Vec::with_capacity(nasals.len());
    let mut i = 0;
    while i < nasals.len() {
        let rest = &nasals[i..];
        if rest.starts_with(&['e', 'a', 'u']) {
            key.push('o');
            i += 3;
        } else if rest.starts_with(&['a', 'u']) {
            key.push('o');
            i += 2;
        } else if rest.starts_with(&['a', 'i']) || rest.starts_with(&['e', 'i']) {
            key.push('e');
            i += 2;
        } else {
            key.push(nasals[i]);
            i += 1;
        }
    }

    // 4. Silent endings. A final "e" protects the consonant before it ("Louise" keeps its
    // "s", "Louis" loses it), and nothing is cut below two characters.
    if key.len() > 3 && key.ends_with(&['e', 's']) {
        key.truncate(key.len() - 2);
    } else if key.len() > 2 && key.ends_with(&['e']) {
        key.truncate(key.len() - 1);
    } else {
        for _ in 0..2 {
            if key.len() > 2 && matches!(key.last(), Some('s' | 'x' | 't' | 'd')) {
                key.pop();
            }
        }
    }

    squash(&key.iter().collect::<String>())
}

/// Edit distance counting an insertion, a deletion, a substitution or a swap of two
/// neighbouring letters as one step each (optimal string alignment).
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut before: Vec<usize> = vec![0; b.len() + 1];
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current: Vec<usize> = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        current[0] = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (previous[j] + 1)
                .min(current[j - 1] + 1)
                .min(previous[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(before[j - 2] + 1);
            }
            current[j] = best;
        }
        std::mem::swap(&mut before, &mut previous);
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

/// One folded word in the three shapes it is compared in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Word {
    plain: String,
    squashed: String,
    sound: String,
}

impl Word {
    fn new(plain: String) -> Self {
        let squashed = squash(&plain);
        let sound = sound_key(&squashed);
        Self {
            plain,
            squashed,
            sound,
        }
    }
}

/// How close two surnames are, weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SurnameLevel {
    TwoLetters,
    /// One word of a compound surname kept in a single entry ("Lopera" / "Garzola Lopera").
    Part,
    SoundsClose,
    OneLetter,
    SoundsSame,
    DoubledLetter,
    Same,
}

impl SurnameLevel {
    fn points(self) -> i32 {
        match self {
            Self::Same => 40,
            Self::DoubledLetter => 38,
            Self::SoundsSame => 34,
            Self::OneLetter => 30,
            Self::SoundsClose => 24,
            Self::Part => 22,
            Self::TwoLetters => 20,
        }
    }

    fn reason(self, a: &str, b: &str) -> String {
        match self {
            Self::Same => "same surname".to_string(),
            Self::DoubledLetter => {
                format!("surname differs only by a doubled letter ({a} / {b})")
            }
            Self::SoundsSame => format!("surname sounds the same ({a} / {b})"),
            Self::OneLetter => format!("surname differs by one letter ({a} / {b})"),
            Self::SoundsClose => format!("surname sounds close ({a} / {b})"),
            Self::Part => format!("surname is one part of the other ({a} / {b})"),
            Self::TwoLetters => format!("surname differs by two letters ({a} / {b})"),
        }
    }
}

fn compare_words(a: &Word, b: &Word) -> Option<SurnameLevel> {
    if a.plain == b.plain {
        return Some(SurnameLevel::Same);
    }
    if a.squashed == b.squashed {
        return Some(SurnameLevel::DoubledLetter);
    }
    if a.sound == b.sound && !a.sound.is_empty() {
        return Some(SurnameLevel::SoundsSame);
    }
    // Short names are too easily one letter apart ("Roy" / "Ray") to tolerate a wrong one.
    let shortest = |x: &str, y: &str| x.chars().count().min(y.chars().count());
    let letters = shortest(&a.squashed, &b.squashed);
    let distance = edit_distance(&a.squashed, &b.squashed);
    if distance == 1 && letters >= 4 {
        return Some(SurnameLevel::OneLetter);
    }
    if shortest(&a.sound, &b.sound) >= 4 && edit_distance(&a.sound, &b.sound) == 1 {
        return Some(SurnameLevel::SoundsClose);
    }
    if distance == 2 && letters >= 6 {
        return Some(SurnameLevel::TwoLetters);
    }
    None
}

/// A surname as written, and the forms it is compared in: without its particles, and with
/// them glued on ("du Bois" is both "bois" and "dubois", so it meets "Dubois" and "Bois").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Surname {
    pub display: String,
    forms: Vec<Word>,
    /// The words of a compound surname ("Garzola Lopera", "Vaubrel-Tissandol"), when each is
    /// long enough to mean something alone.
    parts: Vec<Word>,
}

impl Surname {
    /// `None` when `text` holds no letter at all.
    pub fn parse(text: &str) -> Option<Self> {
        let folded = fold(text);
        let tokens: Vec<&str> = folded.split_whitespace().collect();
        if tokens.is_empty() {
            return None;
        }
        let full: String = tokens.concat();
        let own: Vec<&str> = tokens
            .iter()
            .filter(|t| !PARTICLES.contains(t))
            .copied()
            .collect();
        let core: String = own.concat();
        let mut forms = Vec::with_capacity(2);
        if !core.is_empty() && core != full {
            forms.push(Word::new(core));
        }
        forms.push(Word::new(full));
        let parts = if own.len() > 1 {
            own.iter()
                .filter(|t| t.chars().count() >= 4 && !NOT_A_PART.contains(t))
                .map(|t| Word::new(t.to_string()))
                .collect()
        } else {
            Vec::new()
        };
        Some(Self {
            display: text.split_whitespace().collect::<Vec<_>>().join(" "),
            forms,
            parts,
        })
    }

    fn compare(&self, other: &Surname) -> Option<SurnameLevel> {
        let whole = self
            .forms
            .iter()
            .flat_map(|a| other.forms.iter().filter_map(|b| compare_words(a, b)))
            .max();
        // A whole surname against one word of a compound one, on a confident spelling only.
        let part_of = |whole: &Surname, compound: &Surname| {
            whole.forms.iter().any(|w| {
                compound.parts.iter().any(|p| {
                    compare_words(w, p).is_some_and(|level| level >= SurnameLevel::SoundsSame)
                })
            })
        };
        let part = (part_of(self, other) || part_of(other, self)).then_some(SurnameLevel::Part);
        whole.max(part)
    }
}

/// First names as written, and their words: compared as a set, so order does not matter.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Given {
    pub display: String,
    words: Vec<Word>,
}

impl Given {
    pub fn parse(text: &str) -> Self {
        Self {
            display: text.split_whitespace().collect::<Vec<_>>().join(" "),
            words: fold(text)
                .split_whitespace()
                .map(|t| Word::new(t.to_string()))
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }
}

/// How two first-name words were paired, weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Pairing {
    Abbreviation,
    Variant,
    Sound,
    Exact,
}

/// Endings a first name takes in Latin or in the vernacular, longest first.
const ENDINGS: &[&str] = &["ius", "ias", "us", "ia", "ie", "a", "e", "o"];

/// A first name without its Latin or vernacular ending, and that ending ("" when it has
/// none), so that "Maria" meets "Marie" and "Zacharias" meets "Zacharie". At least two
/// letters are kept.
fn stem(word: &str) -> (&str, &'static str) {
    for suffix in ENDINGS {
        if let Some(stem) = word.strip_suffix(suffix) {
            if stem.chars().count() >= 2 {
                return (stem, suffix);
            }
        }
    }
    (word, "")
}

/// Whether two endings of one stem usually belong to one name of one gender: two masculine
/// forms (Joseph / Josephus, Zacharias / Zacharie) or two feminine ones (Maria / Marie,
/// Anna / Anne). Any other pair may be the masculine and the feminine of a name (Louis /
/// Louise, Emile / Emilie, Julius / Julia).
fn same_gender_endings(a: &str, b: &str) -> bool {
    let masculine = |ending: &str| matches!(ending, "" | "us" | "ius" | "o" | "ias");
    let pair = |x: &str, y: &str| (a == x && b == y) || (a == y && b == x);
    a == b
        || (masculine(a) && masculine(b))
        || pair("a", "e")
        || pair("a", "ia")
        || pair("a", "ie")
        || pair("ia", "ie")
        || pair("ias", "ie")
}

/// Two spellings a register and a tree may hold for one first name: the same stem under
/// another ending (Maria / Marie, Zacharias / Zacharie, Joseph / Josephus), or one wrong
/// letter in a name long enough (Estienne / Etienne, Catharina / Catherine).
fn close_variant(a: &Word, b: &Word) -> bool {
    let (stem_a, end_a) = stem(&a.squashed);
    let (stem_b, end_b) = stem(&b.squashed);
    if stem_a == stem_b {
        return true;
    }
    let long = |x: &str, y: &str| x.chars().count().min(y.chars().count()) >= 6;
    let both_end = !end_a.is_empty() && !end_b.is_empty();
    (both_end && long(stem_a, stem_b) && edit_distance(stem_a, stem_b) == 1)
        || (long(&a.squashed, &b.squashed) && edit_distance(&a.squashed, &b.squashed) == 1)
}

/// Whether two spellings may be the masculine and the feminine of one name: one is the
/// other plus a final "e" or "a" (Louis / Louise, Jean / Jeanne, André / Andrée), or one
/// stem under endings of two genders (Julius / Julia, Emile / Emilie).
fn gender_pair(a: &Word, b: &Word) -> bool {
    let plus = |short: &str, long: &str| long.strip_suffix(['e', 'a']) == Some(short);
    if plus(&a.plain, &b.plain)
        || plus(&b.plain, &a.plain)
        || plus(&a.squashed, &b.squashed)
        || plus(&b.squashed, &a.squashed)
    {
        return true;
    }
    let (stem_a, end_a) = stem(&a.squashed);
    let (stem_b, end_b) = stem(&b.squashed);
    stem_a == stem_b && !same_gender_endings(end_a, end_b)
}

/// "J." or "Jos." for "Joseph" (a prefix of at most three letters), or a written
/// contraction of two or three letters: a first consonant, the last letter, and at most one
/// consonant between them ("Jn" for "Jean", "Bte" for "Baptiste", "Jph" for "Joseph").
fn abbreviates(a: &Word, b: &Word) -> bool {
    let (short, long) = if a.plain.chars().count() <= b.plain.chars().count() {
        (&a.plain, &b.plain)
    } else {
        (&b.plain, &a.plain)
    };
    let s: Vec<char> = short.chars().collect();
    let l: Vec<char> = long.chars().collect();
    if s.len() <= 3 && s.len() < l.len() && l.starts_with(&s) {
        return true;
    }
    let vowel = |c: char| matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y');
    (2..=3).contains(&s.len())
        && l.len() >= s.len() + 2
        && s[0] == l[0]
        && s.last() == l.last()
        && !vowel(s[0])
        && (s.len() == 2 || (!vowel(s[1]) && l[1..l.len() - 1].contains(&s[1])))
}

fn pair_words(a: &Word, b: &Word, pairing: Pairing) -> bool {
    match pairing {
        Pairing::Exact => a.squashed == b.squashed,
        Pairing::Sound => a.sound == b.sound,
        Pairing::Variant => close_variant(a, b),
        Pairing::Abbreviation => abbreviates(a, b),
    }
}

/// What is known of the gender on both sides of a comparison: it decides whether "Louis"
/// may meet "Louise".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sexes {
    Same,
    Differ,
    Unknown,
}

impl Sexes {
    /// From the gender asked for (if any) and a Gramps gender (0 female, 1 male).
    pub fn of(wanted: Option<i64>, actual: i64) -> Self {
        match (wanted, actual) {
            (Some(wanted), 0 | 1) if wanted == actual => Self::Same,
            (Some(_), 0 | 1) => Self::Differ,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum GivenVerdict {
    /// One side has no first name: nothing to compare.
    Unknown,
    Match {
        points: i32,
        reason: String,
    },
    /// Both sides have first names and none is shared.
    Mismatch,
}

/// The pairing of the first-name words of two people, as it is being built.
struct Pairs<'a> {
    a: &'a [Word],
    b: &'a [Word],
    used_a: Vec<bool>,
    used_b: Vec<bool>,
    levels: Vec<Pairing>,
    sexes: Sexes,
    /// A pair was accepted that may be a masculine and a feminine form.
    gendered: bool,
}

impl Pairs<'_> {
    /// "Louis" and "Louise" are not paired when the genders are known to differ.
    fn allowed(&self, x: &Word, y: &Word) -> bool {
        self.sexes != Sexes::Differ || x.plain == y.plain || !gender_pair(x, y)
    }

    /// Word against word, strongest level first.
    fn pair_words(&mut self) {
        for level in [
            Pairing::Exact,
            Pairing::Sound,
            Pairing::Variant,
            Pairing::Abbreviation,
        ] {
            for i in 0..self.a.len() {
                if self.used_a[i] {
                    continue;
                }
                let x = &self.a[i];
                let free = (0..self.b.len()).find(|&j| {
                    !self.used_b[j]
                        && pair_words(x, &self.b[j], level)
                        && self.allowed(x, &self.b[j])
                });
                if let Some(j) = free {
                    self.used_a[i] = true;
                    self.used_b[j] = true;
                    self.levels.push(level);
                    self.gendered |= x.plain != self.b[j].plain && gender_pair(x, &self.b[j]);
                }
            }
        }
    }

    /// A word on one side against a run of words on the other: a compound written in one
    /// word ("Marianne" / "Marie Anne") or initials written together ("JB" / "Jean Baptiste").
    fn pair_runs(&mut self, flipped: bool) {
        let (one, many, used_one, used_many) = if flipped {
            (self.b, self.a, &mut self.used_b, &mut self.used_a)
        } else {
            (self.a, self.b, &mut self.used_a, &mut self.used_b)
        };
        for i in 0..one.len() {
            if used_one[i] {
                continue;
            }
            let word = &one[i];
            let letters: Vec<char> = word.plain.chars().collect();
            let free = |from: usize, count: usize, used: &[bool]| {
                from + count <= many.len() && used[from..from + count].iter().all(|u| !u)
            };
            let mut found: Option<(usize, usize, Pairing)> = None;
            for j in 0..many.len() {
                if free(j, 2, used_many) {
                    let glued = Word::new(format!("{}{}", many[j].plain, many[j + 1].plain));
                    let level = if word.squashed == glued.squashed || word.sound == glued.sound {
                        Some(Pairing::Sound)
                    } else if word.squashed.chars().count() >= 6
                        && edit_distance(&word.squashed, &glued.squashed) == 1
                    {
                        Some(Pairing::Variant)
                    } else {
                        None
                    };
                    if let Some(level) = level {
                        found = Some((j, 2, level));
                        break;
                    }
                }
                let initials = (2..=3).contains(&letters.len())
                    && free(j, letters.len(), used_many)
                    && many[j..j + letters.len()]
                        .iter()
                        .zip(&letters)
                        .all(|(w, c)| w.plain.starts_with(*c));
                if initials {
                    found = Some((j, letters.len(), Pairing::Abbreviation));
                    break;
                }
            }
            if let Some((j, count, level)) = found {
                used_one[i] = true;
                used_many[j..j + count].iter_mut().for_each(|u| *u = true);
                self.levels.push(level);
            }
        }
    }
}

/// Compares two sets of first names: "Joseph" matches "Jean Joseph", in any order. Words
/// are paired by exact spelling, then by sound, then as close variants (Maria / Marie), then
/// as abbreviations; `sexes` keeps "Louis" from "Louise" when both genders are known.
pub fn compare_given(a: &Given, b: &Given, sexes: Sexes) -> GivenVerdict {
    if a.is_empty() || b.is_empty() {
        return GivenVerdict::Unknown;
    }
    let mut pairs = Pairs {
        a: &a.words,
        b: &b.words,
        used_a: vec![false; a.words.len()],
        used_b: vec![false; b.words.len()],
        levels: Vec::new(),
        sexes,
        gendered: false,
    };
    pairs.pair_words();
    pairs.pair_runs(false);
    pairs.pair_runs(true);

    let (Some(&weakest), Some(&strongest)) = (pairs.levels.iter().min(), pairs.levels.iter().max())
    else {
        return GivenVerdict::Mismatch;
    };
    let all_a = pairs.used_a.iter().all(|u| *u);
    let all_b = pairs.used_b.iter().all(|u| *u);
    let (x, y) = (&a.display, &b.display);
    let several = a.words.len() > 1;
    let (points, mut reason) = if all_a && all_b {
        match (weakest, several) {
            (Pairing::Exact, false) => (30, "same first name".to_string()),
            (Pairing::Exact, true) => (30, "same first names".to_string()),
            (Pairing::Sound, false) => (27, format!("first name sounds the same ({x} / {y})")),
            (Pairing::Sound, true) => (27, format!("first names sound the same ({x} / {y})")),
            (Pairing::Variant, false) => (22, format!("first name is a close variant ({x} / {y})")),
            (Pairing::Variant, true) => (22, format!("first names are close variants ({x} / {y})")),
            (Pairing::Abbreviation, false) => (16, format!("first name abbreviated ({x} / {y})")),
            (Pairing::Abbreviation, true) => (16, format!("first names abbreviated ({x} / {y})")),
        }
    } else if all_a || all_b {
        let (few, many) = if all_a { (x, y) } else { (y, x) };
        match weakest {
            Pairing::Exact => (24, format!("first name {few} is one of {many}")),
            Pairing::Sound => (21, format!("first name {few} is one of {many}")),
            Pairing::Variant => (
                18,
                format!("first name {few} is a close variant of part of {many}"),
            ),
            Pairing::Abbreviation if strongest == Pairing::Abbreviation => {
                (10, format!("first name {few} may abbreviate {many}"))
            }
            Pairing::Abbreviation => (16, format!("first name {few} is one of {many}")),
        }
    } else {
        match strongest {
            Pairing::Exact | Pairing::Sound => {
                (12, format!("first names partly match ({x} / {y})"))
            }
            Pairing::Variant => (8, format!("first names partly match ({x} / {y})")),
            Pairing::Abbreviation => return GivenVerdict::Mismatch,
        }
    };
    if pairs.gendered && sexes == Sexes::Unknown {
        reason.push_str(
            "; they may be the masculine and the feminine of one name, and the gender is not \
known on both sides",
        );
        return GivenVerdict::Match {
            points: points - 8,
            reason,
        };
    }
    GivenVerdict::Match { points, reason }
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Julian day number of 31 December 9999: a `sortval` above it is not a date.
const MAX_JDN: i64 = 5_373_484;

/// Gregorian (year, month, day) of a Julian day number, which is what Gramps stores as a
/// date's `sortval` whatever calendar the date was entered in.
pub fn jdn_to_gregorian(jdn: i64) -> (i32, u32, u32) {
    let l = jdn + 68569;
    let n = 4 * l / 146_097;
    let l = l - (146_097 * n + 3) / 4;
    let i = 4000 * (l + 1) / 1_461_001;
    let l = l - 1461 * i / 4 + 31;
    let j = 80 * l / 2447;
    let day = l - 2447 * j / 80;
    let l = j / 11;
    let month = j + 2 - 12 * l;
    let year = 100 * (n - 49) + i + l;
    (year as i32, month as u32, day as u32)
}

/// A date reduced to what the comparison needs. `month`/`day` are 0 when unknown;
/// `qualifier` is set when the date is not a plain one ("about", "estimated", "before", ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DateInfo {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub qualifier: Option<&'static str>,
}

impl DateInfo {
    /// From the fields of a Gramps date: `sortval` (0 when the date is empty or text only),
    /// whether its day and month are filled in, its `modifier` and its `quality`.
    pub fn from_gramps(
        sortval: i64,
        day_known: bool,
        month_known: bool,
        modifier: i64,
        quality: i64,
    ) -> Option<Self> {
        // Nothing, or a number no calendar date stands for: not a date to compare.
        if !(1..=MAX_JDN).contains(&sortval) {
            return None;
        }
        let (year, month, day) = jdn_to_gregorian(sortval);
        let qualifier = match (quality, modifier) {
            (1, _) => Some("estimated"),
            (2, _) => Some("calculated"),
            (_, 1) | (_, 8) => Some("before"),
            (_, 2) => Some("after"),
            (_, 3) => Some("about"),
            (_, 4) | (_, 5) | (_, 7) => Some("from"),
            _ => None,
        };
        Some(Self {
            year,
            month: if month_known { month } else { 0 },
            day: if month_known && day_known { day } else { 0 },
            qualifier,
        })
    }

    /// From a tool argument: "1851", "1851-05" or "1851-05-03", optionally led by "about",
    /// "estimated", "calculated", "before" or "after" (or "~", "abt", "circa", "est", ...).
    pub fn parse(text: &str) -> Result<Self, String> {
        let invalid = || {
            format!(
                "cannot read the date {text:?}: write \"1851\", \"1851-05-03\" or \"about 1849\""
            )
        };
        let lower = text.trim().to_lowercase();
        let start = lower
            .find(|c: char| c.is_ascii_digit())
            .ok_or_else(invalid)?;
        let qualifier = match lower[..start].trim().trim_end_matches('.') {
            "" => None,
            "~" | "about" | "abt" | "around" | "circa" | "ca" | "c" => Some("about"),
            "est" | "estimated" => Some("estimated"),
            "cal" | "calc" | "calculated" => Some("calculated"),
            "before" | "bef" => Some("before"),
            "after" | "aft" => Some("after"),
            _ => return Err(invalid()),
        };
        let mut parts = lower[start..].split('-').map(str::parse::<u32>);
        let mut next = || match parts.next() {
            None => Ok(0),
            Some(Ok(n)) if n > 0 => Ok(n),
            Some(_) => Err(invalid()),
        };
        let (year, month, day) = (next()?, next()?, next()?);
        if parts.next().is_some() || year > 9999 || month > 12 || day > 31 {
            return Err(invalid());
        }
        Ok(Self {
            year: year as i32,
            month,
            day,
            qualifier,
        })
    }

    fn is_exact(&self) -> bool {
        self.qualifier.is_none() && self.month != 0 && self.day != 0
    }

    /// "3 May 1851", "May 1851", "1851", "estimated 1849".
    pub fn display(&self) -> String {
        let month = self
            .month
            .checked_sub(1)
            .and_then(|m| MONTHS.get(m as usize));
        let date = match (month, self.day) {
            (Some(month), 0) => format!("{month} {}", self.year),
            (Some(month), day) => format!("{day} {month} {}", self.year),
            (None, _) => self.year.to_string(),
        };
        match self.qualifier {
            Some(qualifier) => format!("{qualifier} {date}"),
            None => date,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateMatch {
    SameDate,
    SameYear,
    /// Not the same year, but within the tolerance: years apart.
    Within(i32),
    /// One side is "before"/"after" a year and the other falls on the right side of it.
    Compatible,
    /// Further apart than the tolerance: years apart.
    Apart(i32),
    /// Two full dates, neither estimated, that are not the same day: years apart.
    ExactDiffer(i32),
}

/// Compares two dates. Two exact dates must be the same day; as soon as one side is a year
/// only, or estimated/about, the years are compared within `tolerance`.
pub fn compare_dates(a: &DateInfo, b: &DateInfo, tolerance: i32) -> DateMatch {
    let apart = (a.year - b.year).abs();
    if a.is_exact() && b.is_exact() {
        return if (a.year, a.month, a.day) == (b.year, b.month, b.day) {
            DateMatch::SameDate
        } else {
            DateMatch::ExactDiffer(apart)
        };
    }
    let open_ended = |bound: &DateInfo, other: &DateInfo| match bound.qualifier {
        Some("before") => other.year < bound.year,
        Some("after") => other.year > bound.year,
        _ => false,
    };
    match apart {
        0 => DateMatch::SameYear,
        n if n <= tolerance => DateMatch::Within(n),
        _ if open_ended(a, b) || open_ended(b, a) => DateMatch::Compatible,
        n => DateMatch::Apart(n),
    }
}

impl DateMatch {
    /// Points for a birth date; a death date weighs less (see [`score_person`]).
    fn points(self, tolerance: i32) -> i32 {
        match self {
            Self::SameDate => 25,
            Self::SameYear => 18,
            Self::Within(n) => 12 - 8 * (n - 1) / (tolerance - 1).max(1),
            Self::Compatible => 0,
            Self::Apart(n) => -(15 + 2 * (n - tolerance)).min(45),
            Self::ExactDiffer(n) if n > tolerance => -50,
            Self::ExactDiffer(_) => -40,
        }
    }

    fn words(self, tolerance: i32) -> String {
        match self {
            Self::SameDate => "same date".to_string(),
            Self::SameYear => "same year".to_string(),
            Self::Within(_) => format!("within {tolerance} years"),
            Self::Compatible => "compatible".to_string(),
            Self::Apart(n) => format!("{n} years apart"),
            Self::ExactDiffer(_) => "two exact dates that differ".to_string(),
        }
    }
}

/// One name of a person in the tree: the primary name or an alternate one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameForm {
    pub display: String,
    pub given: Given,
    pub surnames: Vec<Surname>,
    pub alternate: bool,
}

impl NameForm {
    /// `surnames` are the entries of the Gramps surname list, each with its prefix
    /// ("de Launay"). With several entries, their concatenation is compared too.
    pub fn new(first_name: &str, surnames: &[String], alternate: bool) -> Self {
        let mut parsed: Vec<Surname> = surnames.iter().filter_map(|s| Surname::parse(s)).collect();
        if parsed.len() > 1 {
            parsed.extend(Surname::parse(&surnames.join(" ")));
        }
        let display = std::iter::once(first_name)
            .chain(surnames.iter().map(String::as_str))
            .flat_map(str::split_whitespace)
            .collect::<Vec<_>>()
            .join(" ");
        Self {
            display,
            given: Given::parse(first_name),
            surnames: parsed,
            alternate,
        }
    }

    /// An alternate name. What it leaves empty is read from the primary name: a married
    /// name often holds a surname only, a nickname a first name only. `display` stays what
    /// the tree holds.
    pub fn alternate(first_name: &str, surnames: &[String], primary: &NameForm) -> Self {
        let mut form = Self::new(first_name, surnames, true);
        if form.given.is_empty() {
            form.given = primary.given.clone();
        }
        if form.surnames.is_empty() {
            form.surnames = primary.surnames.clone();
        }
        form
    }
}

/// A person of the tree, reduced to what the comparison reads.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Person {
    pub handle: String,
    pub gramps_id: String,
    /// Primary name first, then the alternate names.
    pub names: Vec<NameForm>,
    /// Gramps gender: 0 female, 1 male, 2 unknown, 3 other.
    pub gender: i64,
    pub birth: Option<DateInfo>,
    pub death: Option<DateInfo>,
    pub family_list: Vec<String>,
    pub parent_family_list: Vec<String>,
}

impl Person {
    pub fn display_name(&self) -> &str {
        self.names.first().map_or("", |n| n.display.as_str())
    }
}

/// What a person is compared against: the person about to be created, or a relative.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub surname: Option<Surname>,
    pub given: Given,
    pub gender: Option<i64>,
    pub birth: Option<DateInfo>,
    pub death: Option<DateInfo>,
    pub tolerance: i32,
    /// How the reasons introduce the query's own dates: "record says", or "the given person
    /// has" when the query was built from a person of the tree.
    pub says: &'static str,
    /// Set when the name was given as a single word, read as a surname: the same word as a
    /// first name, which is tried too ("Perrine" as a mother).
    pub lone_word: Option<Given>,
}

impl Query {
    /// From a name in one string: "First names Surname" or "Surname, First names". Without a
    /// comma the surname is the last word, or everything from the first particle or article
    /// ("Jean de La Fontaine"). A single word is compared as a surname and as a first name.
    pub fn from_name(text: &str, tolerance: i32) -> Self {
        let mut lone_word = None;
        let (given, surname) = match text.split_once(',') {
            Some((surname, given)) => (given.to_string(), surname.to_string()),
            None => {
                let words: Vec<&str> = text.split_whitespace().collect();
                if let [word] = words[..] {
                    lone_word = Some(Given::parse(word)).filter(|given| !given.is_empty());
                }
                let leads_surname = |w: &&str| {
                    let folded = fold(w);
                    let folded = folded.trim();
                    PARTICLES.contains(&folded) || matches!(folded, "le" | "la" | "l" | "les")
                };
                let last = words.len().saturating_sub(1);
                let split = words
                    .iter()
                    .position(leads_surname)
                    .map_or(last, |p| p.min(last));
                (words[..split].join(" "), words[split..].join(" "))
            }
        };
        Self {
            surname: Surname::parse(&surname),
            given: Given::parse(&given),
            gender: None,
            birth: None,
            death: None,
            tolerance,
            says: "record says",
            lone_word,
        }
    }

    /// From a person already in the tree, to look for that person's namesakes.
    pub fn from_person(person: &Person, tolerance: i32) -> Self {
        let name = person.names.first();
        Self {
            surname: name.and_then(|n| n.surnames.last().cloned()),
            given: name.map(|n| n.given.clone()).unwrap_or_default(),
            gender: Some(person.gender).filter(|g| matches!(g, 0 | 1)),
            birth: person.birth.clone(),
            death: person.death.clone(),
            tolerance,
            says: "the given person has",
            lone_word: None,
        }
    }

    /// Whether there is any name to compare at all.
    pub fn has_name(&self) -> bool {
        self.surname.is_some() || !self.given.is_empty()
    }
}

/// One person against a query: the score, why, and what decides whether a person whose
/// first names differ is listed at all (see [`listed_score`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Scored {
    pub score: i32,
    pub reasons: Vec<String>,
    /// The surname matched but no first name did.
    pub first_names_differ: bool,
    /// Both genders are known and they are not the same.
    pub gender_differs: bool,
    /// The birth or the death is the very same full date on both sides.
    pub same_exact_date: bool,
}

/// One name of a person against the query's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameScore {
    pub points: i32,
    pub reasons: Vec<String>,
    /// A surname was compared on both sides (and matched).
    pub surname_compared: bool,
    /// First names were compared on both sides.
    pub given_compared: bool,
    /// The surname matched but no first name did.
    pub first_names_differ: bool,
}

fn score_name_form(query: &Query, form: &NameForm, sexes: Sexes) -> Option<NameScore> {
    let mut points = 0;
    let mut reasons = Vec::new();
    if form.alternate {
        points -= 2;
        reasons.push(format!("matched on the alternate name {}", form.display));
    }
    let mut surname_level = None;
    if let Some(surname) = &query.surname {
        if form.surnames.is_empty() {
            // Like a missing first name: neither for nor against, as long as the first
            // names match (checked below).
            reasons.push("no surname in the tree".to_string());
        } else {
            let (level, theirs) = form
                .surnames
                .iter()
                .filter_map(|s| surname.compare(s).map(|level| (level, s)))
                .max_by_key(|(level, _)| *level)?;
            points += level.points();
            reasons.push(level.reason(&surname.display, &theirs.display));
            surname_level = Some(level);
        }
    }
    let surname_compared = surname_level.is_some();
    let mut given_compared = true;
    let mut first_names_differ = false;
    match compare_given(&query.given, &form.given, sexes) {
        GivenVerdict::Match { points: p, reason } => {
            points += p;
            reasons.push(reason);
        }
        // Neither a surname nor a first name matched: not the same name.
        GivenVerdict::Mismatch | GivenVerdict::Unknown if !surname_compared => return None,
        // Other first names under a surname that is only loosely alike: not the same name
        // either.
        GivenVerdict::Mismatch if surname_level < Some(SurnameLevel::OneLetter) => return None,
        GivenVerdict::Mismatch => {
            points += FIRST_NAMES_DIFFER;
            first_names_differ = true;
            reasons.push(format!(
                "first names differ ({} / {})",
                query.given.display, form.given.display
            ));
        }
        GivenVerdict::Unknown => {
            given_compared = false;
            if !query.given.is_empty() {
                reasons.push("no first name in the tree".to_string());
            }
        }
    }
    Some(NameScore {
        points,
        reasons,
        surname_compared,
        given_compared,
        first_names_differ,
    })
}

/// Compares the query's name with every name of a person and keeps the best: `None` when
/// none of them matches (a different surname, or neither a surname nor a first name to go
/// by). A surname that matches under first names that do not is kept, flagged
/// `first_names_differ`: the caller decides what to do with it.
pub fn score_names(query: &Query, person: &Person) -> Option<NameScore> {
    let sexes = Sexes::of(query.gender, person.gender);
    let mut best: Option<NameScore> = None;
    let mut consider = |scored: Option<NameScore>| {
        if let Some(scored) = scored {
            if best.as_ref().is_none_or(|b| scored.points > b.points) {
                best = Some(scored);
            }
        }
    };
    for form in &person.names {
        consider(score_name_form(query, form, sexes));
    }
    if let Some(word) = &query.lone_word {
        let as_first_name = Query {
            surname: None,
            given: word.clone(),
            lone_word: None,
            ..query.clone()
        };
        for form in &person.names {
            consider(score_name_form(&as_first_name, form, sexes));
        }
    }
    best
}

/// Name, gender and dates of one person against the query. `None` when the names do not
/// match; otherwise a score that may still be low (same name, dates far apart). Parents and
/// spouses are added on top by [`score_relative`], for a shortlist only, and
/// [`listed_score`] has the last word.
pub fn score_person(query: &Query, person: &Person) -> Option<Scored> {
    let name = score_names(query, person)?;
    let (mut score, mut reasons) = (name.points, name.reasons);
    let mut gender_differs = false;
    if let (Some(wanted), 0 | 1) = (query.gender, person.gender) {
        if wanted == person.gender {
            score += 3;
        } else {
            score -= 30;
            gender_differs = true;
            reasons.push("gender differs".to_string());
        }
    }
    let mut same_exact_date = false;
    let dates = [
        ("birth", &person.birth, &query.birth, 5),
        ("death", &person.death, &query.death, 3),
    ];
    for (what, theirs, ours, weight) in dates {
        if let (Some(theirs), Some(ours)) = (theirs, ours) {
            let verdict = compare_dates(theirs, ours, query.tolerance);
            same_exact_date |= verdict == DateMatch::SameDate;
            score += verdict.points(query.tolerance) * weight / 5;
            reasons.push(format!(
                "{what} {}, {} {} ({})",
                theirs.display(),
                query.says,
                ours.display(),
                verdict.words(query.tolerance)
            ));
        }
    }
    Some(Scored {
        score,
        reasons,
        first_names_differ: name.first_names_differ,
        gender_differs,
        same_exact_date,
    })
}

/// The score a person is listed with, once parents, spouse and place are added to
/// `scored.score` as `score`; `None` when the person is not worth listing.
///
/// A person whose first names differ is only listed on other evidence: an exact birth or
/// death date, a parent or a spouse that agrees, and no known difference of gender. Without
/// a matching spouse the score is capped, since brothers, sisters and twins have all the
/// rest in common.
pub fn listed_score(
    scored: &Scored,
    score: i32,
    parent_agrees: bool,
    spouse_agrees: bool,
) -> Option<i32> {
    let mut score = score.clamp(0, 100);
    if scored.first_names_differ {
        let evidence = scored.same_exact_date || parent_agrees || spouse_agrees;
        if scored.gender_differs || !evidence {
            return None;
        }
        if !spouse_agrees {
            score = score.min(OTHER_FIRST_NAME_CAP);
        }
    }
    (score >= MIN_SCORE).then_some(score)
}

/// A father, mother or spouse given to `find_duplicates`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Relative {
    /// A person of the tree, given by handle or Gramps ID.
    Known { handle: String, query: Query },
    /// Only a name.
    Named(Query),
}

impl Relative {
    pub fn query(&self) -> &Query {
        match self {
            Self::Known { query, .. } | Self::Named(query) => query,
        }
    }

    pub fn handle(&self) -> Option<&str> {
        match self {
            Self::Known { handle, .. } => Some(handle),
            Self::Named(_) => None,
        }
    }
}

/// Points and reason for one relative of a candidate. `role` is "father", "mother" or
/// "spouse"; `actual` holds the candidate's own relatives in that role. The same person, or
/// one with the same name, counts strongly in favour ([`RELATIVE_AGREES`] points or more);
/// a different father or mother counts against; a different spouse does not (people
/// remarry). When only one part of the name could be compared, a match counts a little and
/// nothing counts against.
pub fn score_relative(role: &str, wanted: &Relative, actual: &[&Person]) -> Option<(i32, String)> {
    if let Some(same) = actual
        .iter()
        .find(|p| wanted.handle() == Some(p.handle.as_str()))
    {
        return Some((30, format!("same {role} ({})", same.display_name())));
    }
    let closest = actual
        .iter()
        .filter_map(|p| score_names(wanted.query(), p).map(|name| (name, p)))
        .max_by_key(|(name, _)| name.points);
    if let Some((name, person)) = closest {
        let who = person.display_name();
        if name.first_names_differ {
            return Some((
                0,
                format!("{role} has the same surname but another first name ({who})"),
            ));
        }
        if name.surname_compared && name.given_compared {
            if name.points >= RELATIVE_NAME_MIN {
                return Some(match wanted {
                    Relative::Known { .. } => (20, format!("{role} has a similar name ({who})")),
                    Relative::Named(_) if name.points >= 60 => {
                        (25, format!("{role}'s name matches ({who})"))
                    }
                    Relative::Named(_) => (18, format!("{role}'s name is close ({who})")),
                });
            }
        } else if name.points >= RELATIVE_PART_MIN {
            let part = if name.surname_compared {
                "surname"
            } else {
                "first name"
            };
            return Some((
                8,
                format!(
                    "{role}'s {part} matches ({who}); the rest of the name could not be compared"
                ),
            ));
        }
    }
    let other = actual.first()?;
    (role != "spouse").then(|| (-15, format!("{role} differs ({})", other.display_name())))
}

/// One side of a couple against the father or the mother of a family. `None` when that
/// person is neither the one given nor a namesake. A person of the same surname under other
/// first names is returned too (`first_names_differ`), unless the gender differs: the
/// caller only keeps them next to a partner who matches.
pub fn score_partner(role: &str, wanted: &Relative, actual: &Person) -> Option<Scored> {
    if wanted.handle() == Some(actual.handle.as_str()) {
        return Some(Scored {
            score: 100,
            reasons: vec![format!("{role} is the same person")],
            ..Default::default()
        });
    }
    let scored = score_person(wanted.query(), actual)?;
    let kept = if scored.first_names_differ {
        !scored.gender_differs
    } else {
        scored.score >= MIN_SCORE
    };
    kept.then(|| Scored {
        score: scored.score.clamp(0, 100),
        reasons: scored
            .reasons
            .iter()
            .map(|reason| format!("{role}: {reason}"))
            .collect(),
        ..scored
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(first_name: &str, surname: &str) -> Person {
        Person {
            handle: format!("h-{first_name}-{surname}"),
            names: vec![NameForm::new(first_name, &[surname.to_string()], false)],
            gender: 2,
            ..Default::default()
        }
    }

    fn query(first_name: &str, surname: &str) -> Query {
        Query {
            surname: Surname::parse(surname),
            given: Given::parse(first_name),
            gender: None,
            birth: None,
            death: None,
            tolerance: 5,
            says: "record says",
            lone_word: None,
        }
    }

    fn given_points(a: &str, b: &str, sexes: Sexes) -> Option<i32> {
        match compare_given(&Given::parse(a), &Given::parse(b), sexes) {
            GivenVerdict::Match { points, .. } => Some(points),
            _ => None,
        }
    }

    fn surname_level(a: &str, b: &str) -> Option<SurnameLevel> {
        Surname::parse(a)
            .unwrap()
            .compare(&Surname::parse(b).unwrap())
    }

    fn date(text: &str) -> DateInfo {
        DateInfo::parse(text).unwrap()
    }

    #[test]
    fn fold_strips_accents_case_and_punctuation() {
        assert_eq!(fold("Élise"), "elise");
        assert_eq!(fold("Jean-Baptiste"), "jean baptiste");
        assert_eq!(fold("d'Aubrécourt"), "d aubrecourt");
        assert_eq!(fold("Strauß"), "strauss");
        assert_eq!(fold("Lætitia Sørensen"), "laetitia sorensen");
        assert_eq!(fold("J."), "j ");
    }

    #[test]
    fn fold_keeps_non_latin_letters() {
        assert_eq!(fold("Иван"), "иван");
    }

    #[test]
    fn squash_collapses_doubled_letters() {
        assert_eq!(squash("dorvall"), "dorval");
        assert_eq!(squash("matthieu"), "mathieu");
        assert_eq!(squash("abc"), "abc");
    }

    #[test]
    fn sound_key_merges_phonetic_spellings() {
        for (a, b) in [
            ("kessler", "quessler"),
            ("lambertin", "lambertain"),
            ("sabatier", "zabatier"),
            ("tissier", "tyssier"),
            ("durand", "durant"),
            ("dupont", "dupond"),
            ("henri", "henry"),
            ("josef", "joseph"),
            ("catherine", "katherine"),
            ("mathurin", "maturin"),
            ("jehan", "jean"),
            ("raymond", "remond"),
            ("jacques", "jacque"),
            ("schmidt", "schmitt"),
        ] {
            assert_eq!(sound_key(a), sound_key(b), "{a} / {b}");
        }
    }

    #[test]
    fn sound_key_keeps_distinct_names_apart() {
        for (a, b) in [
            ("louis", "louise"),
            ("jean", "jeanne"),
            ("martin", "martine"),
            ("francois", "francoise"),
            ("dorval", "morval"),
            ("lambertin", "lamberton"),
        ] {
            assert_ne!(sound_key(a), sound_key(b), "{a} / {b}");
        }
    }

    #[test]
    fn sound_key_passes_non_latin_letters_through() {
        assert_eq!(sound_key("иван"), "иван");
    }

    #[test]
    fn edit_distance_counts_single_steps() {
        assert_eq!(edit_distance("dorval", "dorval"), 0);
        assert_eq!(edit_distance("dorval", "morval"), 1);
        assert_eq!(edit_distance("dorval", "dorvla"), 1);
        assert_eq!(edit_distance("dorval", "dorvaul"), 1);
        assert_eq!(edit_distance("dorval", "dorva"), 1);
        assert_eq!(edit_distance("dorval", "morvel"), 2);
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("abc", ""), 3);
    }

    #[test]
    fn surnames_from_the_acceptance_list_match() {
        assert_eq!(
            surname_level("Lambertin", "Lambertain"),
            Some(SurnameLevel::SoundsSame)
        );
        assert_eq!(
            surname_level("Kessler", "Quessler"),
            Some(SurnameLevel::SoundsSame)
        );
        assert_eq!(
            surname_level("Dorval", "Dorvall"),
            Some(SurnameLevel::DoubledLetter)
        );
    }

    #[test]
    fn surnames_ignore_case_accents_hyphens_and_particles() {
        assert_eq!(surname_level("DORVAL", "dorval"), Some(SurnameLevel::Same));
        assert_eq!(
            surname_level("Aubrécourt", "Aubrecourt"),
            Some(SurnameLevel::Same)
        );
        assert_eq!(
            surname_level("Saint-Aubret", "Saint Aubret"),
            Some(SurnameLevel::Same)
        );
        assert_eq!(
            surname_level("de Launoy", "Launoy"),
            Some(SurnameLevel::Same)
        );
        assert_eq!(
            surname_level("de Launoy", "Delaunoy"),
            Some(SurnameLevel::Same)
        );
        assert_eq!(surname_level("Le Roux", "Leroux"), Some(SurnameLevel::Same));
        assert_eq!(
            surname_level("d'Aubrécourt", "Aubrecourt"),
            Some(SurnameLevel::Same)
        );
    }

    #[test]
    fn surnames_tolerate_one_or_two_wrong_letters_even_the_first() {
        assert_eq!(
            surname_level("Dorval", "Morval"),
            Some(SurnameLevel::OneLetter)
        );
        assert_eq!(
            surname_level("Lambertin", "Lamberton"),
            Some(SurnameLevel::OneLetter)
        );
        assert_eq!(
            surname_level("Lambertin", "Bambertun"),
            Some(SurnameLevel::TwoLetters)
        );
        assert_eq!(surname_level("Dorval", "Kessler"), None);
        assert_eq!(surname_level("Lambertin", "Lambrechts"), None);
    }

    #[test]
    fn short_surnames_need_more_than_one_shared_letter_pattern() {
        // Three letters, one of them different: too weak to report.
        assert_eq!(surname_level("Roy", "Ray"), None);
        // Five letters, two of them different: also too weak.
        assert_eq!(surname_level("Vabel", "Vobil"), None);
    }

    #[test]
    fn a_two_letter_surname_only_matches_itself() {
        for other in ["Lin", "Lee", "Liu", "Lim", "Liang", "Le", "Lu"] {
            assert_eq!(surname_level("Li", other), None, "{other}");
        }
        assert_eq!(surname_level("Li", "LI"), Some(SurnameLevel::Same));
    }

    #[test]
    fn one_word_of_a_compound_surname_matches_lower() {
        for (one, compound) in [
            ("Lopera", "Garzola Lopera"),
            ("Garzola", "Garzola Lopera"),
            ("Tissandol", "Vaubrel-Tissandol"),
            ("Aubret", "Saint-Aubret"),
        ] {
            assert_eq!(
                surname_level(one, compound),
                Some(SurnameLevel::Part),
                "{one}"
            );
            assert_eq!(
                surname_level(compound, one),
                Some(SurnameLevel::Part),
                "{one}"
            );
        }
        let scored = score_person(&query("Ana", "Lopera"), &person("Ana", "Garzola Lopera"));
        let scored = scored.unwrap();
        assert_eq!(scored.score, 22 + 30);
        assert_eq!(
            scored.reasons[0],
            "surname is one part of the other (Lopera / Garzola Lopera)"
        );
        // Not on a loose spelling, not on a word that means nothing alone, not on a particle.
        assert_eq!(surname_level("Lopira", "Garzola Lopera"), None);
        assert_eq!(surname_level("Saint", "Saint-Aubret"), None);
        assert_eq!(
            surname_level("Berg", "van der Berg"),
            Some(SurnameLevel::Same)
        );
        assert_eq!(surname_level("Vander", "van der Berg"), None);
    }

    #[test]
    fn first_names_match_as_sets() {
        let verdict =
            |a: &str, b: &str| compare_given(&Given::parse(a), &Given::parse(b), Sexes::Unknown);
        assert_eq!(
            verdict("Jean Joseph", "Joseph Jean"),
            GivenVerdict::Match {
                points: 30,
                reason: "same first names".to_string()
            }
        );
        assert_eq!(
            verdict("Joseph", "Jean Joseph"),
            GivenVerdict::Match {
                points: 24,
                reason: "first name Joseph is one of Jean Joseph".to_string()
            }
        );
        assert_eq!(
            verdict("Jean-Joseph", "Joseph"),
            GivenVerdict::Match {
                points: 24,
                reason: "first name Joseph is one of Jean-Joseph".to_string()
            }
        );
        assert_eq!(
            verdict("Jean Joseph", "Joseph Marie"),
            GivenVerdict::Match {
                points: 12,
                reason: "first names partly match (Jean Joseph / Joseph Marie)".to_string()
            }
        );
        assert_eq!(verdict("Joseph", "Marie"), GivenVerdict::Mismatch);
        assert_eq!(verdict("", "Marie"), GivenVerdict::Unknown);
        assert_eq!(verdict("Marie", ""), GivenVerdict::Unknown);
    }

    #[test]
    fn first_names_tolerate_spelling_and_abbreviations() {
        let points = |a: &str, b: &str| given_points(a, b, Sexes::Unknown);
        assert_eq!(points("Catherine", "Katherine"), Some(27));
        assert_eq!(points("Matthieu", "Mathieu"), Some(30));
        assert_eq!(points("Jos.", "Joseph"), Some(16));
        assert_eq!(points("J.", "Jean Joseph"), Some(10));
        assert_eq!(points("J. Joseph", "Jean Joseph"), Some(16));
        // An initial is not enough when the other names differ.
        assert_eq!(points("J. Marie", "Jean Pierre"), None);
    }

    #[test]
    fn first_names_match_in_a_latin_or_vernacular_form() {
        let verdict =
            |a: &str, b: &str| compare_given(&Given::parse(a), &Given::parse(b), Sexes::Unknown);
        assert_eq!(
            verdict("Marie", "Maria"),
            GivenVerdict::Match {
                points: 22,
                reason: "first name is a close variant (Marie / Maria)".to_string()
            }
        );
        for (record, tree) in [
            ("Catherine", "Catharina"),
            ("Étienne", "Estienne"),
            ("Zacharie", "Zacharias"),
            ("Anne", "Anna"),
            ("Joseph", "Josephus"),
            ("Ursule", "Ursula"),
        ] {
            assert_eq!(
                given_points(record, tree, Sexes::Unknown),
                Some(22),
                "{record} / {tree}"
            );
            assert_eq!(
                given_points(tree, record, Sexes::Unknown),
                Some(22),
                "{tree} / {record}"
            );
        }
        assert_eq!(
            verdict("Maria Anna", "Marie Anne Louise"),
            GivenVerdict::Match {
                points: 18,
                reason: "first name Maria Anna is a close variant of part of Marie Anne Louise"
                    .to_string()
            }
        );
        // Below an exact match, above an abbreviation.
        assert!(given_points("Marie", "Marie", Sexes::Unknown) > Some(22));
        assert!(given_points("M.", "Marie", Sexes::Unknown) < Some(22));
    }

    #[test]
    fn compound_first_names_match_glued_or_split() {
        let verdict =
            |a: &str, b: &str| compare_given(&Given::parse(a), &Given::parse(b), Sexes::Unknown);
        assert_eq!(
            verdict("Marianne", "Marie Anne Louise"),
            GivenVerdict::Match {
                points: 18,
                reason: "first name Marianne is a close variant of part of Marie Anne Louise"
                    .to_string()
            }
        );
        assert_eq!(
            verdict("Marie Anne", "Marianne"),
            GivenVerdict::Match {
                points: 22,
                reason: "first names are close variants (Marie Anne / Marianne)".to_string()
            }
        );
        assert_eq!(
            verdict("Annemarie", "Anne-Marie"),
            GivenVerdict::Match {
                points: 27,
                reason: "first name sounds the same (Annemarie / Anne-Marie)".to_string()
            }
        );
    }

    #[test]
    fn written_abbreviations_of_first_names_match() {
        let verdict =
            |a: &str, b: &str| compare_given(&Given::parse(a), &Given::parse(b), Sexes::Unknown);
        assert_eq!(
            verdict("JB", "Jean-Baptiste"),
            GivenVerdict::Match {
                points: 16,
                reason: "first name abbreviated (JB / Jean-Baptiste)".to_string()
            }
        );
        assert_eq!(
            verdict("Jn Bte", "Jean-Baptiste"),
            GivenVerdict::Match {
                points: 16,
                reason: "first names abbreviated (Jn Bte / Jean-Baptiste)".to_string()
            }
        );
        for short in ["J.-B.", "J. B.", "Jean Bte", "Jn Baptiste"] {
            assert_eq!(
                given_points(short, "Jean-Baptiste", Sexes::Unknown),
                Some(16),
                "{short}"
            );
        }
        assert_eq!(given_points("Jph", "Joseph", Sexes::Unknown), Some(16));
        // A short name of its own is not read as a contraction of a longer one.
        assert_eq!(given_points("Luc", "Ludovic", Sexes::Unknown), None);
        assert_eq!(given_points("Ada", "Amanda", Sexes::Unknown), None);
        assert_eq!(given_points("Anne", "Adrienne", Sexes::Unknown), None);
        assert_eq!(given_points("Marie", "Marguerite", Sexes::Unknown), None);
    }

    #[test]
    fn masculine_and_feminine_forms_are_kept_apart_by_gender() {
        for (he, she) in [
            ("Louis", "Louise"),
            ("Jean", "Jeanne"),
            ("François", "Françoise"),
            ("André", "Andrée"),
            ("Paul", "Paule"),
            ("Julius", "Julia"),
            ("Émile", "Émilie"),
            ("Léon", "Léonie"),
            ("Eugène", "Eugénie"),
        ] {
            // Known to be a man and a woman: two different names.
            assert_eq!(given_points(he, she, Sexes::Differ), None, "{he} / {she}");
            // Known to be of the same gender: one name, two spellings.
            assert!(
                given_points(he, she, Sexes::Same) >= Some(22),
                "{he} / {she}"
            );
            // Not known: matched lower, and the reason says why.
            let unknown = compare_given(&Given::parse(he), &Given::parse(she), Sexes::Unknown);
            let GivenVerdict::Match { points, reason } = unknown else {
                panic!("{he} / {she} should match when the gender is unknown");
            };
            assert!(
                points < given_points(he, she, Sexes::Same).unwrap(),
                "{he} / {she}"
            );
            assert!(
                reason.ends_with(
                    "they may be the masculine and the feminine of one name, and the gender is \
not known on both sides"
                ),
                "{reason}"
            );
        }
        // The same spelling is never held against the gender here (`score_person` does it).
        assert_eq!(given_points("Camille", "Camille", Sexes::Differ), Some(30));
        assert_eq!(given_points("Marie", "Maria", Sexes::Differ), Some(22));
    }

    #[test]
    fn a_translated_first_name_or_a_nickname_is_not_matched() {
        // The known limit: nothing here knows that these are one name.
        for (a, b) in [
            ("Henri", "Hendrik"),
            ("Jean", "Johannes"),
            ("Guillaume", "Wilhelm"),
            ("Anne", "Nanette"),
        ] {
            assert_eq!(given_points(a, b, Sexes::Unknown), None, "{a} / {b}");
        }
        // Different names that are one letter apart stay different when they are short.
        assert_eq!(given_points("Alice", "Aline", Sexes::Unknown), None);
        assert_eq!(given_points("Paul", "Saul", Sexes::Unknown), None);
    }

    #[test]
    fn julian_day_numbers_convert_to_gregorian_dates() {
        assert_eq!(jdn_to_gregorian(2_397_246), (1851, 5, 3));
        assert_eq!(jdn_to_gregorian(2_396_394), (1849, 1, 1));
        // 14 Floréal VII in the French Republican calendar.
        assert_eq!(jdn_to_gregorian(2_378_254), (1799, 5, 3));
        assert_eq!(jdn_to_gregorian(2_451_545), (2000, 1, 1));
    }

    #[test]
    fn gramps_dates_keep_their_precision_and_qualifier() {
        let full = DateInfo::from_gramps(2_397_246, true, true, 0, 0).unwrap();
        assert_eq!(full.display(), "3 May 1851");
        assert!(full.is_exact());

        let year_only = DateInfo::from_gramps(2_396_394, false, false, 0, 0).unwrap();
        assert_eq!(year_only.display(), "1849");
        assert!(!year_only.is_exact());

        let estimated = DateInfo::from_gramps(2_396_394, false, false, 0, 1).unwrap();
        assert_eq!(estimated.display(), "estimated 1849");

        let about = DateInfo::from_gramps(2_397_246, true, true, 3, 0).unwrap();
        assert_eq!(about.display(), "about 3 May 1851");
        assert!(!about.is_exact());

        let month = DateInfo::from_gramps(2_397_244, false, true, 0, 0).unwrap();
        assert_eq!(month.display(), "May 1851");

        // Empty and text-only dates have no sortval.
        assert_eq!(DateInfo::from_gramps(0, false, false, 6, 0), None);
    }

    #[test]
    fn an_absurd_sortval_is_no_date() {
        let last = DateInfo::from_gramps(MAX_JDN, true, true, 0, 0).unwrap();
        assert_eq!(last.display(), "31 December 9999");
        for sortval in [MAX_JDN + 1, i64::MAX / 4, i64::MAX, -1, i64::MIN] {
            assert_eq!(
                DateInfo::from_gramps(sortval, true, true, 0, 0),
                None,
                "{sortval}"
            );
        }
    }

    #[test]
    fn date_arguments_parse() {
        assert_eq!(date("1851").display(), "1851");
        assert_eq!(date("1851-05").display(), "May 1851");
        assert_eq!(date("1851-05-03").display(), "3 May 1851");
        assert_eq!(date(" About 1849 ").display(), "about 1849");
        assert_eq!(date("~1849").display(), "about 1849");
        assert_eq!(date("est. 1849").display(), "estimated 1849");
        assert_eq!(date("before 1849-06").display(), "before June 1849");
        for bad in [
            "",
            "May 1851",
            "1851-13",
            "1851-05-32",
            "1851-05-03-01",
            "soon 1851",
            "0",
        ] {
            let error = DateInfo::parse(bad).unwrap_err();
            assert!(error.contains("1851-05-03"), "{bad:?}: {error}");
        }
    }

    #[test]
    fn dates_compare_exactly_or_within_the_tolerance() {
        let compare = |a: &str, b: &str| compare_dates(&date(a), &date(b), 5);
        assert_eq!(compare("1851-05-03", "1851-05-03"), DateMatch::SameDate);
        assert_eq!(
            compare("1851-05-03", "1851-06-07"),
            DateMatch::ExactDiffer(0)
        );
        assert_eq!(
            compare("1820-05-03", "1851-05-03"),
            DateMatch::ExactDiffer(31)
        );
        assert_eq!(compare("est 1849", "1851-05-03"), DateMatch::Within(2));
        assert_eq!(compare("1851", "1851-05-03"), DateMatch::SameYear);
        assert_eq!(
            compare("about 1851-05-01", "1851-05-03"),
            DateMatch::SameYear
        );
        assert_eq!(compare("1820", "1850"), DateMatch::Apart(30));
        assert_eq!(compare("before 1849", "1830"), DateMatch::Compatible);
        assert_eq!(compare("1830", "after 1800"), DateMatch::Compatible);
        assert_eq!(compare("before 1849", "1860"), DateMatch::Apart(11));
    }

    #[test]
    fn date_points_reward_agreement_and_punish_conflicts() {
        assert_eq!(DateMatch::SameDate.points(5), 25);
        assert_eq!(DateMatch::SameYear.points(5), 18);
        assert_eq!(DateMatch::Within(1).points(5), 12);
        assert_eq!(DateMatch::Within(5).points(5), 4);
        assert_eq!(DateMatch::Within(1).points(1), 12);
        assert_eq!(DateMatch::Compatible.points(5), 0);
        assert_eq!(DateMatch::Apart(6).points(5), -17);
        assert_eq!(DateMatch::Apart(30).points(5), -45);
        assert_eq!(DateMatch::ExactDiffer(0).points(5), -40);
        assert_eq!(DateMatch::ExactDiffer(30).points(5), -50);
    }

    #[test]
    fn estimated_birth_matches_an_exact_one_within_the_tolerance() {
        let mut joseph = person("Joseph", "Lambertin");
        joseph.birth = DateInfo::from_gramps(2_396_394, false, false, 0, 1);
        let mut wanted = query("Jean Joseph", "Lambertin");
        wanted.birth = Some(date("1851-05-03"));

        let scored = score_person(&wanted, &joseph).unwrap();
        assert_eq!(scored.score, 40 + 24 + 10);
        assert_eq!(
            scored.reasons,
            vec![
                "same surname",
                "first name Joseph is one of Jean Joseph",
                "birth estimated 1849, record says 3 May 1851 (within 5 years)",
            ]
        );

        // Outside the tolerance, the same pair counts against the match.
        wanted.tolerance = 1;
        let scored = score_person(&wanted, &joseph).unwrap();
        assert_eq!(scored.score, 40 + 24 - 17);
        assert!(scored.reasons[2].ends_with("(2 years apart)"), "{scored:?}");
    }

    #[test]
    fn two_exact_birth_dates_that_differ_count_strongly_against() {
        let mut twin = person("Pierre", "Dorval");
        twin.birth = DateInfo::from_gramps(2_397_246, true, true, 0, 0);
        let mut wanted = query("Pierre", "Dorval");
        wanted.birth = Some(date("1851-06-07"));

        let scored = score_person(&wanted, &twin).unwrap();
        assert_eq!(scored.score, 40 + 30 - 40);
        assert_eq!(
            scored.reasons[2],
            "birth 3 May 1851, record says 7 June 1851 (two exact dates that differ)"
        );
    }

    #[test]
    fn father_and_son_of_the_same_name_score_low() {
        let mut father = person("Pierre", "Dorval");
        father.gender = 1;
        father.birth = DateInfo::from_gramps(2_385_801, false, false, 0, 0);
        assert_eq!(father.birth.as_ref().unwrap().year, 1820);
        let mut son = query("Pierre", "Dorval");
        son.gender = Some(1);
        son.birth = Some(date("1850"));

        let scored = score_person(&son, &father).unwrap();
        assert_eq!(scored.score, 40 + 30 + 3 - 45);
        assert!(scored.score < 40, "father and son must rank low");
        assert_eq!(
            scored.reasons[2],
            "birth 1820, record says 1850 (30 years apart)"
        );
    }

    #[test]
    fn another_surname_is_not_a_candidate() {
        assert_eq!(
            score_person(&query("Joseph", "Dorval"), &person("Joseph", "Kessler")),
            None
        );
        // Neither a surname nor a first name to go by.
        assert_eq!(
            score_person(&query("Joseph", ""), &person("Marie", "Dorval")),
            None
        );
    }

    #[test]
    fn a_surname_under_other_first_names_is_kept_and_flagged() {
        let scored = score_person(&query("Joseph", "Dorval"), &person("Marie", "Dorval")).unwrap();
        assert_eq!(
            scored,
            Scored {
                score: 40 - 25,
                reasons: vec![
                    "same surname".to_string(),
                    "first names differ (Joseph / Marie)".to_string()
                ],
                first_names_differ: true,
                ..Default::default()
            }
        );
        // Alone, that is not worth listing.
        assert_eq!(listed_score(&scored, scored.score, false, false), None);

        // One wrong letter in the surname is still that surname; a looser likeness is not.
        let close = score_person(&query("Joseph", "Dorval"), &person("Marie", "Morval"));
        assert!(close.is_some_and(|scored| scored.first_names_differ));
        for surname in ["Bambertun", "Lambertin Vaubrel"] {
            assert_eq!(
                score_person(&query("Joseph", "Lambertin"), &person("Marie", surname)),
                None,
                "{surname}"
            );
            assert!(
                score_person(&query("Marie", "Lambertin"), &person("Marie", surname)).is_some(),
                "{surname}"
            );
        }
    }

    #[test]
    fn other_first_names_are_listed_on_other_evidence_only() {
        let mut hendrik = person("Hendrik", "Dorval");
        hendrik.gender = 1;
        hendrik.birth = Some(date("1820-08-07"));
        let mut wanted = query("Henri", "Dorval");
        wanted.gender = Some(1);
        wanted.birth = Some(date("1820-08-07"));

        // The same exact birth date: listed, with the difference spelled out.
        let scored = score_person(&wanted, &hendrik).unwrap();
        assert!(scored.first_names_differ && scored.same_exact_date);
        assert_eq!(scored.score, 40 - 25 + 3 + 25);
        assert_eq!(scored.reasons[1], "first names differ (Henri / Hendrik)");
        assert_eq!(listed_score(&scored, scored.score, false, false), Some(43));

        // A year alone is not evidence; a parent or a spouse is.
        wanted.birth = Some(date("1820"));
        let scored = score_person(&wanted, &hendrik).unwrap();
        assert!(!scored.same_exact_date);
        assert_eq!(listed_score(&scored, scored.score, false, false), None);
        assert_eq!(
            listed_score(&scored, scored.score + 25, true, false),
            Some(50)
        );
        // Brothers and twins share everything but the first name: capped without a spouse.
        assert_eq!(
            listed_score(&scored, scored.score + 50, true, false),
            Some(50)
        );
        assert_eq!(
            listed_score(&scored, scored.score + 50, true, true),
            Some(40 - 25 + 3 + 18 + 50)
        );

        // A known difference of gender rules the person out whatever else agrees.
        wanted.gender = Some(0);
        wanted.birth = Some(date("1820-08-07"));
        let scored = score_person(&wanted, &hendrik).unwrap();
        assert!(scored.gender_differs);
        assert_eq!(listed_score(&scored, scored.score + 50, true, true), None);
    }

    #[test]
    fn a_name_match_is_listed_from_the_minimum_score() {
        let scored = Scored::default();
        assert_eq!(listed_score(&scored, MIN_SCORE - 1, false, false), None);
        assert_eq!(
            listed_score(&scored, MIN_SCORE, false, false),
            Some(MIN_SCORE)
        );
        assert_eq!(listed_score(&scored, 130, false, false), Some(100));
    }

    #[test]
    fn a_close_first_name_with_everything_else_in_common_scores_high() {
        let mut maria = person("Maria", "Kerdoncuff");
        maria.gender = 0;
        maria.birth = Some(date("1820-08-07"));
        let mut wanted = query("Marie", "Kerdoncuff");
        wanted.gender = Some(0);
        wanted.birth = Some(date("1820-08-07"));

        let scored = score_person(&wanted, &maria).unwrap();
        assert_eq!(scored.score, 40 + 22 + 3 + 25);
        assert!(!scored.first_names_differ);
        assert_eq!(
            scored.reasons,
            vec![
                "same surname",
                "first name is a close variant (Marie / Maria)",
                "birth 7 August 1820, record says 7 August 1820 (same date)",
            ]
        );
    }

    #[test]
    fn a_person_without_a_surname_is_compared_by_first_name() {
        let perrine = person("Perrine", "");
        assert_eq!(perrine.display_name(), "Perrine");
        let scored = score_person(&query("Perrine", "Chabrol"), &perrine).unwrap();
        assert_eq!(scored.score, 30);
        assert_eq!(
            scored.reasons,
            vec!["no surname in the tree", "same first name"]
        );
        assert!(!scored.first_names_differ);
        // Only when the first name matches.
        assert_eq!(score_person(&query("Jeanne", "Chabrol"), &perrine), None);
        assert_eq!(score_person(&query("", "Chabrol"), &perrine), None);
    }

    #[test]
    fn an_alternate_name_takes_what_it_lacks_from_the_primary_name() {
        let mut ursule = person("Ursule", "Pralong");
        let married = NameForm::alternate("", &["Vernay".to_string()], &ursule.names[0]);
        assert_eq!(married.display, "Vernay");
        ursule.names.push(married);
        let nickname = NameForm::alternate("Nanette", &[], &ursule.names[0]);
        ursule.names.push(nickname);

        let scored = score_person(&query("Ursule", "Vernay"), &ursule).unwrap();
        assert_eq!(scored.score, 40 + 30 - 2);
        assert_eq!(
            scored.reasons,
            vec![
                "matched on the alternate name Vernay",
                "same surname",
                "same first name",
            ]
        );
        // Another first name under the married name is not "no first name in the tree".
        let scored = score_person(&query("Agathe", "Vernay"), &ursule).unwrap();
        assert!(scored.first_names_differ);
        assert_eq!(scored.reasons[2], "first names differ (Agathe / Ursule)");
        // The nickname goes with the primary surname.
        let scored = score_person(&query("Nanette", "Pralong"), &ursule).unwrap();
        assert_eq!(scored.score, 40 + 30 - 2);
    }

    #[test]
    fn a_missing_first_name_is_neutral() {
        let scored = score_person(&query("Joseph", "Dorval"), &person("", "Dorval")).unwrap();
        assert_eq!(scored.score, 40);
        assert_eq!(
            scored.reasons,
            vec!["same surname", "no first name in the tree"]
        );
        let scored = score_person(&query("", "Dorval"), &person("Joseph", "Dorval")).unwrap();
        assert_eq!(scored.reasons, vec!["same surname"]);
    }

    #[test]
    fn gender_counts_only_when_both_are_known() {
        let mut marie = person("Marie", "Dorval");
        let mut wanted = query("Marie", "Dorval");
        wanted.gender = Some(0);
        assert_eq!(score_person(&wanted, &marie).unwrap().score, 70);
        marie.gender = 0;
        assert_eq!(score_person(&wanted, &marie).unwrap().score, 73);
        marie.gender = 1;
        let scored = score_person(&wanted, &marie).unwrap();
        assert_eq!(scored.score, 40);
        assert!(scored.reasons.contains(&"gender differs".to_string()));
    }

    #[test]
    fn alternate_names_are_compared_too() {
        let mut married = person("Marie", "Kessler");
        married
            .names
            .push(NameForm::new("Marie", &["Dorvall".to_string()], true));
        let scored = score_person(&query("Marie", "Dorval"), &married).unwrap();
        assert_eq!(scored.score, 38 + 30 - 2);
        assert_eq!(
            scored.reasons,
            vec![
                "matched on the alternate name Marie Dorvall",
                "surname differs only by a doubled letter (Dorval / Dorvall)",
                "same first name",
            ]
        );
    }

    #[test]
    fn the_primary_name_wins_over_an_equal_alternate_one() {
        let mut both = person("Marie", "Dorval");
        both.names
            .push(NameForm::new("Marie", &["Dorval".to_string()], true));
        let scored = score_person(&query("Marie", "Dorval"), &both).unwrap();
        assert_eq!(scored.reasons, vec!["same surname", "same first name"]);
    }

    #[test]
    fn several_surnames_match_alone_or_together() {
        let double = Person {
            names: vec![NameForm::new(
                "Ana",
                &["Garzola".to_string(), "Lopera".to_string()],
                false,
            )],
            gender: 2,
            ..Default::default()
        };
        assert_eq!(double.display_name(), "Ana Garzola Lopera");
        for surname in ["Garzola", "Lopera", "Garzola Lopera", "Garzola-Lopera"] {
            let scored = score_person(&query("Ana", surname), &double);
            assert_eq!(scored.map(|s| s.score), Some(70), "{surname}");
        }
    }

    #[test]
    fn names_in_one_string_are_split() {
        let split = |text: &str| {
            let q = Query::from_name(text, 5);
            (
                q.given.display.clone(),
                q.surname.map(|s| s.display).unwrap_or_default(),
            )
        };
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(split("Pierre Lambertin"), pair("Pierre", "Lambertin"));
        assert_eq!(split("Jean Joseph Kessler"), pair("Jean Joseph", "Kessler"));
        assert_eq!(
            split("Kessler, Jean Joseph"),
            pair("Jean Joseph", "Kessler")
        );
        assert_eq!(split("Marie de Launoy"), pair("Marie", "de Launoy"));
        assert_eq!(split("Marie Le Roux"), pair("Marie", "Le Roux"));
        assert_eq!(split("Dorval"), pair("", "Dorval"));
        assert_eq!(split("de Launoy"), pair("", "de Launoy"));
        assert_eq!(split(""), pair("", ""));
        assert!(!Query::from_name(" ", 5).has_name());

        // A single word may be a first name as well.
        let lone = |text: &str| Query::from_name(text, 5).lone_word.map(|g| g.display);
        assert_eq!(lone("Perrine").as_deref(), Some("Perrine"));
        assert_eq!(lone("Perrine Chabrol"), None);
        assert_eq!(lone("Chabrol, Perrine"), None);
        assert_eq!(lone("de Launoy"), None);
    }

    #[test]
    fn a_matching_parent_counts_strongly_in_favour() {
        let father = person("Pierre", "Lambertin");
        let other = person("Jacques", "Vaubrel");
        let by_handle = Relative::Known {
            handle: father.handle.clone(),
            query: Query::from_person(&father, 5),
        };
        let by_name = Relative::Named(Query::from_name("Pierre Lambertain", 5));

        assert_eq!(
            score_relative("father", &by_handle, &[&father]),
            Some((30, "same father (Pierre Lambertin)".to_string()))
        );
        assert_eq!(
            score_relative("father", &by_name, &[&father]),
            Some((25, "father's name matches (Pierre Lambertin)".to_string()))
        );
        // A namesake of the person given by handle: likely a duplicate of that parent.
        let namesake = person("Pierre", "Lambertain");
        assert_eq!(
            score_relative("father", &by_handle, &[&namesake]),
            Some((
                20,
                "father has a similar name (Pierre Lambertain)".to_string()
            ))
        );
        assert_eq!(
            score_relative("father", &by_name, &[&other]),
            Some((-15, "father differs (Jacques Vaubrel)".to_string()))
        );
        assert_eq!(score_relative("father", &by_name, &[]), None);
    }

    #[test]
    fn a_relative_known_by_one_part_of_the_name_counts_a_little() {
        let named = |text: &str| Relative::Named(Query::from_name(text, 5));
        let wife = person("Perrine", "Chabrol");
        let rest = "the rest of the name could not be compared";
        // A lone word is a first name or a surname.
        assert_eq!(
            score_relative("spouse", &named("Perrine"), &[&wife]),
            Some((
                8,
                format!("spouse's first name matches (Perrine Chabrol); {rest}")
            ))
        );
        assert_eq!(
            score_relative("mother", &named("Chabrol"), &[&wife]),
            Some((
                8,
                format!("mother's surname matches (Perrine Chabrol); {rest}")
            ))
        );
        assert_eq!(
            score_relative("mother", &named("Kessler"), &[&wife]),
            Some((-15, "mother differs (Perrine Chabrol)".to_string()))
        );
        // No surname in the tree: the first name is all there is to compare.
        let unnamed = person("Perrine", "");
        assert_eq!(
            score_relative("mother", &named("Perrine Chabrol"), &[&unnamed]),
            Some((8, format!("mother's first name matches (Perrine); {rest}")))
        );
        assert_eq!(
            score_relative("mother", &named("Jeanne Chabrol"), &[&unnamed]),
            Some((-15, "mother differs (Perrine)".to_string()))
        );
        // The surname under another first name is neither for nor against.
        assert_eq!(
            score_relative("mother", &named("Agathe Chabrol"), &[&wife]),
            Some((
                0,
                "mother has the same surname but another first name (Perrine Chabrol)".to_string()
            ))
        );
    }

    #[test]
    fn a_different_spouse_does_not_count_against() {
        let wanted = Relative::Named(Query::from_name("Marie Kessler", 5));
        let wife = person("Marie", "Quessler");
        let other = person("Jeanne", "Vaubrel");
        assert_eq!(
            score_relative("spouse", &wanted, &[&other, &wife]),
            Some((25, "spouse's name matches (Marie Quessler)".to_string()))
        );
        assert_eq!(score_relative("spouse", &wanted, &[&other]), None);
    }

    #[test]
    fn partners_are_the_same_person_or_a_namesake() {
        let pierre = person("Pierre", "Lambertin");
        let namesake = person("Pierre", "Lambertain");
        let wanted = Relative::Known {
            handle: pierre.handle.clone(),
            query: Query::from_person(&pierre, 5),
        };
        assert_eq!(
            score_partner("father", &wanted, &pierre),
            Some(Scored {
                score: 100,
                reasons: vec!["father is the same person".to_string()],
                ..Default::default()
            })
        );
        assert_eq!(
            score_partner("father", &wanted, &namesake),
            Some(Scored {
                score: 64,
                reasons: vec![
                    "father: surname sounds the same (Lambertin / Lambertain)".to_string(),
                    "father: same first name".to_string(),
                ],
                ..Default::default()
            })
        );
        // The surname under another first name: kept for the caller to weigh, unless the
        // gender is known to differ.
        assert_eq!(
            score_partner("father", &wanted, &person("Paul", "Lambertin")),
            Some(Scored {
                score: 15,
                reasons: vec![
                    "father: same surname".to_string(),
                    "father: first names differ (Pierre / Paul)".to_string(),
                ],
                first_names_differ: true,
                ..Default::default()
            })
        );
        let mut he = person("Pierre", "Lambertin");
        he.gender = 1;
        let wanted = Relative::Known {
            handle: "another".to_string(),
            query: Query::from_person(&he, 5),
        };
        let mut she = person("Paule", "Lambertin");
        she.gender = 0;
        assert_eq!(score_partner("father", &wanted, &she), None);
        assert_eq!(
            score_partner("father", &wanted, &person("Paul", "Kessler")),
            None
        );
    }
}
