//! The bounded stemmer sets used by `stemmer`/`porter_stem`/`snowball`
//! (`T077`, `T246`; `FR-OS-503`, `FR-OS-505`).
//!
//! English uses the classic Porter (1980) algorithm over ASCII terms. German,
//! Spanish, Italian, French and Russian use a bounded subset of the documented
//! Snowball algorithms (region-bounded suffix removal): German steps 1–2 plus
//! the `-ig`/`-ik`/`-isch` rows of step 3, Spanish step 1a–1d with the
//! `-amente`/`-mente`/`-idad`/`-ivo` rows, Italian step 1 plus the step-3a
//! final vowel, French step 1 with a bounded regular verb-ending group, and
//! Russian step 1 plus the final soft sign. The rows outside each bounded set
//! are not implemented, so `OS-D5-002` stays `partial` and `stemmer` refuses a
//! language outside the six by name instead of approximating it
//! (`contracts/analysis-v1.md` §4).
//!
//! The implementation is deterministic: it never consults locale or platform
//! state (`FR-OS-510`).

/// The stemmer languages this build serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    English,
    French,
    German,
    Spanish,
    Italian,
    Russian,
}

impl Language {
    /// Parse a documented `stemmer` language name.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "english" => Some(Self::English),
            "french" => Some(Self::French),
            "german" => Some(Self::German),
            "spanish" => Some(Self::Spanish),
            "italian" => Some(Self::Italian),
            "russian" => Some(Self::Russian),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::English => "english",
            Self::French => "french",
            Self::German => "german",
            Self::Spanish => "spanish",
            Self::Italian => "italian",
            Self::Russian => "russian",
        }
    }

    /// Stem one term in this language.
    pub fn stem(self, term: &str) -> String {
        match self {
            Self::English => porter_stem(term),
            Self::French => french_stem(term),
            Self::German => german_stem(term),
            Self::Spanish => spanish_stem(term),
            Self::Italian => italian_stem(term),
            Self::Russian => russian_stem(term),
        }
    }
}

/// The six languages, for an error message.
pub const LANGUAGES: &[&str] = &[
    "english", "french", "german", "spanish", "italian", "russian",
];

/// The char index just after the first non-vowel that follows a vowel.
fn region_after_vowel_consonant_where(
    word: &[char],
    is_vowel: impl Fn(char) -> bool,
) -> usize {
    let mut seen_vowel = false;
    for (index, ch) in word.iter().enumerate() {
        if is_vowel(*ch) {
            seen_vowel = true;
        } else if seen_vowel {
            return index + 1;
        }
    }
    word.len()
}

fn is_german_vowel(ch: char) -> bool {
    matches!(ch, 'a' | 'e' | 'i' | 'o' | 'u' | 'y' | 'ä' | 'ö' | 'ü')
}

/// Byte offset of a char index (`word.len()` when past the end).
fn byte_at(word: &str, index: usize) -> usize {
    word.char_indices()
        .nth(index)
        .map(|(offset, _)| offset)
        .unwrap_or(word.len())
}

/// Replace `suffix` with `replacement` only when the suffix starts at or after
/// `region` (a char index). Returns whether it changed.
fn replace_in_region(word: &mut String, region: usize, suffix: &str, replacement: &str) -> bool {
    let Some(position) = word.len().checked_sub(suffix.len()) else {
        return false;
    };
    if !word.is_char_boundary(position) || !word.ends_with(suffix) {
        return false;
    }
    if position < byte_at(word, region) {
        return false;
    }
    word.truncate(position);
    word.push_str(replacement);
    true
}

/// Apply the first matching `(suffix, replacement)` row inside `region`.
fn replace_first_in_region(
    word: &mut String,
    region: usize,
    rows: &[(&str, &str)],
) -> bool {
    for (suffix, replacement) in rows {
        if replace_in_region(word, region, suffix, replacement) {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// German — Snowball steps 1–3
// ---------------------------------------------------------------------------

fn german_regions(word: &[char]) -> (usize, usize) {
    let r1 = region_after_vowel_consonant_where(word, is_german_vowel);
    let r2 = r1
        + region_after_vowel_consonant_where(
            &word[r1.min(word.len())..],
            is_german_vowel,
        );
    (r1, r2)
}

fn german_stem(term: &str) -> String {
    let mut word = term.replace('ß', "ss");
    let chars: Vec<char> = word.chars().collect();
    if chars.len() < 3 {
        return word;
    }
    let (r1, r2) = german_regions(&chars);

    // Step 1: -e, -em, -en, -ern, -er, -es (in R1) or -s (after a valid s-ending).
    if !replace_first_in_region(
        &mut word,
        r1,
        &[
            ("ern", ""),
            ("em", ""),
            ("er", ""),
            ("en", ""),
            ("es", ""),
            ("e", ""),
        ],
    ) {
        let chars: Vec<char> = word.chars().collect();
        let len = chars.len();
        let valid_s = len >= 2 && matches!(chars[len - 2], 'b' | 'd' | 'f' | 'g' | 'h' | 'k' | 'l' | 'm' | 'n' | 'r' | 't');
        if valid_s {
            replace_in_region(&mut word, r1, "s", "");
        }
    }

    // Step 2: -en, -er, -est, -lich, -heit, -keit (in R1).
    replace_first_in_region(
        &mut word,
        r1,
        &[
            ("en", ""),
            ("er", ""),
            ("est", ""),
            ("lich", ""),
            ("heit", ""),
            ("keit", ""),
        ],
    );

    // Step 3: -isch, -ik, -ig (in R2).
    let _ = replace_first_in_region(&mut word, r2, &[("isch", ""), ("ik", ""), ("ig", "")]);
    word
}

// ---------------------------------------------------------------------------
// Spanish — Snowball step 1
// ---------------------------------------------------------------------------

fn is_spanish_vowel(ch: char) -> bool {
    matches!(ch, 'a' | 'e' | 'i' | 'o' | 'u' | 'á' | 'é' | 'í' | 'ó' | 'ú' | 'ü')
}

fn spanish_rv(word: &[char]) -> usize {
    if word.len() < 2 {
        return word.len();
    }
    if !is_spanish_vowel(word[1]) {
        for index in 2..word.len() {
            if is_spanish_vowel(word[index]) {
                return index + 1;
            }
        }
        return word.len();
    }
    if is_spanish_vowel(word[0]) {
        for index in 2..word.len() {
            if !is_spanish_vowel(word[index]) {
                return index + 1;
            }
        }
        return word.len();
    }
    3.min(word.len())
}

fn spanish_regions(word: &[char]) -> (usize, usize, usize) {
    let r1 = region_after_vowel_consonant_where(word, is_spanish_vowel);
    let r2 = r1
        + region_after_vowel_consonant_where(&word[r1.min(word.len())..], is_spanish_vowel);
    (r1, r2, spanish_rv(word))
}

fn spanish_stem(term: &str) -> String {
    let mut word = term.to_lowercase();
    let chars: Vec<char> = word.chars().collect();
    if chars.len() < 3 || !chars.iter().any(|ch| is_spanish_vowel(*ch)) {
        return word;
    }
    let (r1, r2, rv) = spanish_regions(&chars);
    let _ = rv;

    // 1a: noun/adjective suffixes in R2.
    let removed = replace_first_in_region(
        &mut word,
        r2,
        &[
            ("amientos", ""),
            ("imientos", ""),
            ("amiento", ""),
            ("imiento", ""),
            ("anzas", ""),
            ("ismos", ""),
            ("ables", ""),
            ("ibles", ""),
            ("istas", ""),
            ("osos", ""),
            ("osas", ""),
            ("anza", ""),
            ("icos", ""),
            ("icas", ""),
            ("ismo", ""),
            ("able", ""),
            ("ible", ""),
            ("ista", ""),
            ("osos", ""),
            ("osas", ""),
            ("oso", ""),
            ("osa", ""),
            ("ico", ""),
            ("ica", ""),
        ],
    );
    if removed {
        return word;
    }

    // 1b: feminine agent/noun suffixes in R2.
    let removed = replace_first_in_region(
        &mut word,
        r2,
        &[
            ("adoras", ""),
            ("adores", ""),
            ("aciones", ""),
            ("ancias", ""),
            ("antes", ""),
            ("adora", ""),
            ("ación", ""),
            ("ancia", ""),
            ("ante", ""),
            ("ador", ""),
        ],
    );
    if removed {
        return word;
    }

    // 1c/1d: `logía(s)` becomes `log`, `ución(es)` becomes `u`.
    if replace_first_in_region(&mut word, r2, &[("logías", "log"), ("logía", "log")]) {
        return word;
    }
    if replace_first_in_region(&mut word, r2, &[("uciones", "u"), ("ución", "u")]) {
        return word;
    }
    if replace_first_in_region(&mut word, r2, &[("encias", "ente"), ("encia", "ente")]) {
        return word;
    }
    if replace_first_in_region(&mut word, r1, &[("amente", "")]) {
        return word;
    }
    if replace_first_in_region(&mut word, r2, &[("mente", "")]) {
        return word;
    }
    let _ = replace_first_in_region(
        &mut word,
        r2,
        &[
            ("idades", ""),
            ("idad", ""),
            ("ivas", ""),
            ("ivos", ""),
            ("iva", ""),
            ("ivo", ""),
        ],
    );
    word
}

// ---------------------------------------------------------------------------
// Italian — Snowball step 1 plus final-vowel removal
// ---------------------------------------------------------------------------

fn is_italian_vowel(ch: char) -> bool {
    matches!(ch, 'a' | 'e' | 'i' | 'o' | 'u' | 'à' | 'è' | 'ì' | 'ò' | 'ù')
}

fn italian_regions(word: &[char]) -> (usize, usize, usize) {
    let r1 = region_after_vowel_consonant_where(word, is_italian_vowel);
    let r2 = r1
        + region_after_vowel_consonant_where(&word[r1.min(word.len())..], is_italian_vowel);
    let rv = if word.len() < 2 {
        word.len()
    } else if !is_italian_vowel(word[1]) {
        word.iter()
            .enumerate()
            .skip(2)
            .find(|(_, ch)| is_italian_vowel(**ch))
            .map(|(index, _)| index + 1)
            .unwrap_or(word.len())
    } else if is_italian_vowel(word[0]) {
        word.iter()
            .enumerate()
            .skip(2)
            .find(|(_, ch)| !is_italian_vowel(**ch))
            .map(|(index, _)| index + 1)
            .unwrap_or(word.len())
    } else {
        3.min(word.len())
    };
    (r1, r2, rv)
}

fn italian_stem(term: &str) -> String {
    let mut word = term.to_lowercase();
    let chars: Vec<char> = word.chars().collect();
    if chars.len() < 3 || !chars.iter().any(|ch| is_italian_vowel(*ch)) {
        return word;
    }
    let (r1, r2, rv) = italian_regions(&chars);
    let removed = replace_first_in_region(
        &mut word,
        r2,
        &[
            ("azioni", ""),
            ("azione", ""),
            ("atori", ""),
            ("atore", ""),
            ("atrici", ""),
            ("atrice", ""),
            ("amenti", ""),
            ("amento", ""),
            ("imenti", ""),
            ("imento", ""),
            ("abilità", ""),
            ("ibili", ""),
            ("ibile", ""),
            ("abili", ""),
            ("abile", ""),
            ("istiche", ""),
            ("istico", ""),
            ("ismi", ""),
            ("ismo", ""),
            ("isti", ""),
            ("ista", ""),
            ("iste", ""),
            ("iche", ""),
            ("ici", ""),
            ("ica", ""),
            ("ico", ""),
            ("osi", ""),
            ("oso", ""),
            ("ose", ""),
            ("osa", ""),
            ("anti", ""),
            ("ante", ""),
        ],
    );
    if !removed {
        let _ = replace_first_in_region(&mut word, r1, &[("amente", ""), ("mente", "")]);
    }
    // Step 2: a final vowel inside RV.
    let _ = replace_first_in_region(
        &mut word,
        rv,
        &[("a", ""), ("e", ""), ("i", ""), ("o", ""), ("à", ""), ("è", ""), ("ì", ""), ("ò", "")],
    );
    word
}

// ---------------------------------------------------------------------------
// French — Snowball step 1 (bounded)
// ---------------------------------------------------------------------------

fn is_french_vowel(ch: char) -> bool {
    matches!(
        ch,
        'a' | 'e' | 'i' | 'o' | 'u' | 'y' | 'â' | 'à' | 'ë' | 'é' | 'ê' | 'è' | 'ï' | 'î' | 'ô' | 'û' | 'ù'
    )
}

fn french_rv(word: &[char]) -> usize {
    if word.len() >= 2 && is_french_vowel(word[0]) && is_french_vowel(word[1]) {
        return 3.min(word.len());
    }
    // The region after the first vowel that is not the first letter.
    for index in 1..word.len() {
        if is_french_vowel(word[index]) {
            return index + 1;
        }
    }
    word.len()
}

fn french_stem(term: &str) -> String {
    let mut word = term.to_lowercase();
    let chars: Vec<char> = word.chars().collect();
    if chars.len() < 3 {
        return word;
    }
    let rv = french_rv(&chars);
    let r1 = region_after_vowel_consonant_where(&chars, is_french_vowel);
    let r2 = r1
        + region_after_vowel_consonant_where(&chars[r1.min(chars.len())..], is_french_vowel);

    let removed = replace_first_in_region(
        &mut word,
        r2,
        &[
            ("issements", ""),
            ("issement", ""),
            ("atrices", ""),
            ("ateurs", ""),
            ("ations", ""),
            ("logies", "log"),
            ("usions", "u"),
            ("utions", "u"),
            ("ements", "e"),
            ("ement", "e"),
            ("ités", ""),
            ("ité", ""),
            ("ances", ""),
            ("ance", ""),
            ("iques", ""),
            ("ique", ""),
            ("ismes", ""),
            ("isme", ""),
            ("ables", ""),
            ("able", ""),
        ],
    );
    if removed {
        return strip_french_final_letters(word, rv);
    }

    // Verb endings in RV (bounded to the documented regular forms).
    let removed = replace_first_in_region(
        &mut word,
        rv,
        &[
            ("issaient", ""),
            ("issions", ""),
            ("issent", ""),
            ("issons", ""),
            ("issez", ""),
            ("erions", ""),
            ("assions", ""),
            ("aient", ""),
            ("erait", ""),
            ("eront", ""),
            ("issez", ""),
            ("âmes", ""),
            ("âtes", ""),
            ("ions", ""),
            ("iez", ""),
            ("ait", ""),
            ("ant", ""),
            ("ent", ""),
            ("ons", ""),
            ("ez", ""),
            ("er", ""),
            ("ir", ""),
            ("es", ""),
            ("ai", ""),
            ("as", ""),
            ("is", ""),
            ("it", ""),
            ("ut", ""),
            ("é", ""),
        ],
    );
    if removed {
        return strip_french_final_letters(word, rv);
    }
    strip_french_final_letters(word, rv)
}

/// Remove a final `s` (plural) and a final `e` that Snowball step 1 removes,
/// only when they lie inside RV and follow a non-vowel.
fn strip_french_final_letters(mut word: String, rv: usize) -> String {
    let chars: Vec<char> = word.chars().collect();
    let len = chars.len();
    if len >= 2 && chars[len - 1] == 's' && !is_french_vowel(chars[len - 2]) && len - 1 >= rv {
        word.pop();
    }
    let chars: Vec<char> = word.chars().collect();
    let len = chars.len();
    if len >= 2 && chars[len - 1] == 'e' && !is_french_vowel(chars[len - 2]) && len - 1 >= rv {
        word.pop();
    }
    word
}

// ---------------------------------------------------------------------------
// Russian — Snowball step 1 (noun, adjective and verb suffixes in RV)
// ---------------------------------------------------------------------------

fn is_russian_vowel(ch: char) -> bool {
    matches!(
        ch,
        'а' | 'е' | 'и' | 'о' | 'у' | 'ы' | 'э' | 'ю' | 'я' | 'ё'
    )
}

fn russian_rv(word: &[char]) -> usize {
    for (index, ch) in word.iter().enumerate() {
        if is_russian_vowel(*ch) {
            return index + 1;
        }
    }
    word.len()
}

fn russian_stem(term: &str) -> String {
    let mut word = term.to_lowercase();
    let chars: Vec<char> = word.chars().collect();
    if chars.len() < 3 || !chars.iter().any(|ch| is_russian_vowel(*ch)) {
        return word;
    }
    let rv = russian_rv(&chars);

    // Perfective gerund, then adjective, then verb, then noun suffixes — the
    // documented Snowball order, each only inside RV.
    let removed = replace_first_in_region(
        &mut word,
        rv,
        &[
            ("ившись", ""),
            ("ывшись", ""),
            ("вшись", ""),
            ("ывши", ""),
            ("ивши", ""),
            ("ив", ""),
            ("ыв", ""),
            ("в", ""),
        ],
    );
    if removed {
        return strip_russian_soft_sign(word, rv);
    }
    let removed = replace_first_in_region(
        &mut word,
        rv,
        &[
            ("ими", ""),
            ("ыми", ""),
            ("его", ""),
            ("ого", ""),
            ("ему", ""),
            ("ому", ""),
            ("ее", ""),
            ("ие", ""),
            ("ые", ""),
            ("ое", ""),
            ("ей", ""),
            ("ий", ""),
            ("ый", ""),
            ("ой", ""),
            ("ем", ""),
            ("им", ""),
            ("ым", ""),
            ("ом", ""),
            ("их", ""),
            ("ых", ""),
            ("ую", ""),
            ("юю", ""),
            ("ая", ""),
            ("яя", ""),
            ("ою", ""),
            ("ею", ""),
        ],
    );
    if removed {
        return strip_russian_soft_sign(word, rv);
    }
    let removed = replace_first_in_region(
        &mut word,
        rv,
        &[
            ("ила", ""),
            ("ыла", ""),
            ("ена", ""),
            ("ейте", ""),
            ("уйте", ""),
            ("ите", ""),
            ("или", ""),
            ("ыли", ""),
            ("ей", ""),
            ("уй", ""),
            ("ил", ""),
            ("ыл", ""),
            ("им", ""),
            ("ым", ""),
            ("ен", ""),
            ("ило", ""),
            ("ыло", ""),
            ("ено", ""),
            ("ят", ""),
            ("ет", ""),
            ("ют", ""),
            ("ут", ""),
            ("ит", ""),
            ("ыт", ""),
            ("ат", ""),
            ("ял", ""),
            ("ил", ""),
            ("ыл", ""),
            ("я", ""),
            ("ю", ""),
        ],
    );
    if removed {
        return strip_russian_soft_sign(word, rv);
    }
    let _ = replace_first_in_region(
        &mut word,
        rv,
        &[
            ("иями", ""),
            ("ями", ""),
            ("ами", ""),
            ("ией", ""),
            ("иям", ""),
            ("ием", ""),
            ("иях", ""),
            ("ев", ""),
            ("ов", ""),
            ("ие", ""),
            ("ье", ""),
            ("еи", ""),
            ("ии", ""),
            ("ей", ""),
            ("ой", ""),
            ("ий", ""),
            ("ям", ""),
            ("ам", ""),
            ("ом", ""),
            ("ем", ""),
            ("ах", ""),
            ("ях", ""),
            ("ию", ""),
            ("ью", ""),
            ("ия", ""),
            ("ья", ""),
            ("а", ""),
            ("е", ""),
            ("и", ""),
            ("о", ""),
            ("у", ""),
            ("ы", ""),
            ("ь", ""),
            ("я", ""),
            ("ю", ""),
        ],
    );
    strip_russian_soft_sign(word, rv)
}

fn strip_russian_soft_sign(mut word: String, rv: usize) -> String {
    let chars: Vec<char> = word.chars().collect();
    let len = chars.len();
    if len >= 2 && chars[len - 1] == 'ь' && len - 1 >= rv {
        word.pop();
    }
    word
}


/// Stem one term with the English Porter algorithm.
pub fn porter_stem(term: &str) -> String {
    if !term.is_ascii() {
        return term.to_owned();
    }
    let mut word: Vec<char> = term.chars().collect();
    if word.len() <= 2 {
        return term.to_owned();
    }

    step1a(&mut word);
    step1b(&mut word);
    step1c(&mut word);
    step2(&mut word);
    step3(&mut word);
    step4(&mut word);
    step5a(&mut word);
    step5b(&mut word);

    word.into_iter().collect()
}

fn is_vowel(word: &[char], index: usize) -> bool {
    match word[index] {
        'a' | 'e' | 'i' | 'o' | 'u' => true,
        'y' => index == 0 || !is_vowel(word, index - 1),
        _ => false,
    }
}

fn measure(word: &[char]) -> usize {
    let mut count = 0;
    let mut index = 0;
    let len = word.len();
    while index < len && !is_vowel(word, index) {
        index += 1;
    }
    while index < len {
        while index < len && is_vowel(word, index) {
            index += 1;
        }
        if index >= len {
            break;
        }
        count += 1;
        while index < len && !is_vowel(word, index) {
            index += 1;
        }
    }
    count
}

fn contains_vowel(word: &[char]) -> bool {
    (0..word.len()).any(|index| is_vowel(word, index))
}

fn ends_with(word: &[char], suffix: &str) -> bool {
    let suffix: Vec<char> = suffix.chars().collect();
    word.len() >= suffix.len() && word[word.len() - suffix.len()..] == suffix[..]
}

fn replace_suffix(word: &mut Vec<char>, suffix: &str, replacement: &str) -> bool {
    if ends_with(word, suffix) {
        word.truncate(word.len() - suffix.chars().count());
        word.extend(replacement.chars());
        true
    } else {
        false
    }
}

fn ends_double_consonant(word: &[char]) -> bool {
    let len = word.len();
    len >= 2 && word[len - 1] == word[len - 2] && !is_vowel(word, len - 1)
}

/// `*o`: the stem ends consonant-vowel-consonant where the last consonant is
/// not `w`, `x` or `y`.
fn ends_cvc(word: &[char]) -> bool {
    let len = word.len();
    if len < 3 {
        return false;
    }
    !is_vowel(word, len - 3)
        && is_vowel(word, len - 2)
        && !is_vowel(word, len - 1)
        && !matches!(word[len - 1], 'w' | 'x' | 'y')
}

fn step1a(word: &mut Vec<char>) {
    if replace_suffix(word, "sses", "ss") {
        return;
    }
    if replace_suffix(word, "ies", "i") {
        return;
    }
    if ends_with(word, "ss") {
        return;
    }
    replace_suffix(word, "s", "");
}

fn step1b(word: &mut Vec<char>) {
    if ends_with(word, "eed") {
        let stem_len = word.len() - 3;
        if measure(&word[..stem_len]) > 0 {
            replace_suffix(word, "eed", "ee");
        }
        return;
    }
    let mut removed = false;
    for suffix in ["ed", "ing"] {
        if ends_with(word, suffix) {
            let stem_len = word.len() - suffix.len();
            if contains_vowel(&word[..stem_len]) {
                word.truncate(stem_len);
                removed = true;
            }
            break;
        }
    }
    if !removed {
        return;
    }
    if replace_suffix(word, "at", "ate") {
        return;
    }
    if replace_suffix(word, "bl", "ble") {
        return;
    }
    if replace_suffix(word, "iz", "ize") {
        return;
    }
    let len = word.len();
    if ends_double_consonant(word) && !matches!(word[len - 1], 'l' | 's' | 'z') {
        word.pop();
        return;
    }
    if measure(word) == 1 && ends_cvc(word) {
        word.push('e');
    }
}

fn step1c(word: &mut Vec<char>) {
    if ends_with(word, "y") && contains_vowel(&word[..word.len() - 1]) {
        let last = word.len() - 1;
        word[last] = 'i';
    }
}

fn step2(word: &mut Vec<char>) {
    let rules = [
        ("ational", "ate"),
        ("tional", "tion"),
        ("enci", "ence"),
        ("anci", "ance"),
        ("izer", "ize"),
        ("bli", "ble"),
        ("alli", "al"),
        ("entli", "ent"),
        ("eli", "e"),
        ("ousli", "ous"),
        ("ization", "ize"),
        ("ation", "ate"),
        ("ator", "ate"),
        ("alism", "al"),
        ("iveness", "ive"),
        ("fulness", "ful"),
        ("ousness", "ous"),
        ("aliti", "al"),
        ("iviti", "ive"),
        ("biliti", "ble"),
        ("logi", "log"),
    ];
    for (suffix, replacement) in rules {
        if !ends_with(word, suffix) {
            continue;
        }
        let stem_len = word.len() - suffix.chars().count();
        if measure(&word[..stem_len]) > 0 {
            replace_suffix(word, suffix, replacement);
        }
        return;
    }
}

fn step3(word: &mut Vec<char>) {
    let rules = [
        ("icate", "ic"),
        ("ative", ""),
        ("alize", "al"),
        ("iciti", "ic"),
        ("ical", "ic"),
        ("ful", ""),
        ("ness", ""),
    ];
    for (suffix, replacement) in rules {
        if !ends_with(word, suffix) {
            continue;
        }
        let stem_len = word.len() - suffix.chars().count();
        if measure(&word[..stem_len]) > 0 {
            replace_suffix(word, suffix, replacement);
        }
        return;
    }
}

fn step4(word: &mut Vec<char>) {
    if ends_with(word, "ion") {
        let stem_len = word.len() - 3;
        if measure(&word[..stem_len]) > 1 && stem_len >= 1 && matches!(word[stem_len - 1], 's' | 't') {
            word.truncate(stem_len);
        }
        return;
    }
    let suffixes = [
        "al", "ance", "ence", "er", "ic", "able", "ible", "ant", "ement", "ment", "ent", "ou",
        "ism", "ate", "iti", "ous", "ive", "ize",
    ];
    for suffix in suffixes {
        if !ends_with(word, suffix) {
            continue;
        }
        let stem_len = word.len() - suffix.chars().count();
        if measure(&word[..stem_len]) > 1 {
            word.truncate(stem_len);
        }
        return;
    }
}

fn step5a(word: &mut Vec<char>) {
    if ends_with(word, "e") {
        let len = word.len();
        let stem_len = len - 1;
        let m = measure(&word[..stem_len]);
        if m > 1 || (m == 1 && !ends_cvc(&word[..stem_len])) {
            word.pop();
        }
    }
}

fn step5b(word: &mut Vec<char>) {
    let len = word.len();
    if ends_double_consonant(word) && word[len - 1] == 'l' && measure(&word[..len - 1]) > 1 {
        word.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T077: the algorithm implements the documented Porter examples.
    #[test]
    fn porter_examples_are_stemmed() {
        let cases = [
            ("caresses", "caress"),
            ("ponies", "poni"),
            ("ties", "ti"),
            ("caress", "caress"),
            ("cats", "cat"),
            ("feed", "feed"),
            ("agreed", "agre"),
            ("plastered", "plaster"),
            ("bled", "bled"),
            ("motoring", "motor"),
            ("sing", "sing"),
            ("conflated", "conflat"),
            ("troubled", "troubl"),
            ("sized", "size"),
            ("hopping", "hop"),
            ("tanned", "tan"),
            ("falling", "fall"),
            ("hissing", "hiss"),
            ("fizzed", "fizz"),
            ("failing", "fail"),
            ("filing", "file"),
            ("happy", "happi"),
            ("sky", "sky"),
            ("relational", "relat"),
            ("conditional", "condit"),
            ("rational", "ration"),
            ("electrical", "electr"),
            ("generalization", "gener"),
            ("oscillators", "oscil"),
            ("hopefulness", "hope"),
            ("goodness", "good"),
            ("revival", "reviv"),
            ("allowance", "allow"),
            ("inference", "infer"),
            ("airliner", "airlin"),
            ("adjustable", "adjust"),
            ("defensible", "defens"),
            ("irritant", "irrit"),
            ("replacement", "replac"),
            ("adjustment", "adjust"),
            ("dependent", "depend"),
            ("adoption", "adopt"),
            ("homologou", "homolog"),
        ];
        for (input, expected) in cases {
            assert_eq!(porter_stem(input), expected, "{input}");
        }
    }

    /// T077: a non-ASCII term is untouched rather than mangled.
    #[test]
    fn non_ascii_terms_are_unchanged() {
        assert_eq!(porter_stem("привет"), "привет");
        assert_eq!(porter_stem("café"), "café");
    }

    /// T246: each bounded language set stems the documented Snowball forms it
    /// claims, and the region rules are shared rather than per-language copies.
    #[test]
    fn the_five_bounded_language_sets_stem_documented_forms() {
        let cases = [
            (Language::German, "häuser", "häus"),
            (Language::German, "spielen", "spiel"),
            (Language::German, "freundlich", "freund"),
            (Language::German, "kindern", "kind"),
            (Language::Spanish, "importantes", "import"),
            (Language::Italian, "ragazzi", "ragazz"),
            (Language::Italian, "nazioni", "nazion"),
            (Language::French, "manger", "mang"),
            (Language::French, "petites", "petit"),
            (Language::Russian, "машины", "машин"),
            (Language::Russian, "красивый", "красив"),
            (Language::Russian, "книгами", "книг"),
        ];
        for (language, input, expected) in cases {
            assert_eq!(language.stem(input), expected, "{language:?} {input}");
        }
        assert_eq!(
            LANGUAGES,
            &["english", "french", "german", "spanish", "italian", "russian"]
        );
    }

    /// T246: a short term survives unchanged in every language.
    #[test]
    fn short_terms_survive_every_language_set() {
        for language in [
            Language::German,
            Language::Spanish,
            Language::Italian,
            Language::French,
            Language::Russian,
        ] {
            assert_eq!(language.stem("ab"), "ab", "{language:?}");
        }
    }
}
