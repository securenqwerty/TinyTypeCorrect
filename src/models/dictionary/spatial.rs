//! O(1) physical keyboard spatial model and stack-allocated weighted
//! Damerau-Levenshtein distance for QWERTY and ЙЦУКЕН layouts.

/// Maximum word length supported by stack buffers.
pub const MAX_STACK_CHARS: usize = 48;

const UNKNOWN: (i8, i8) = (-1, -1);

// Quarter-key coordinates for staggered QWERTY rows.
const ASCII_POS: [(i8, i8); 26] = {
    let mut table = [UNKNOWN; 26];
    let rows: [&[u8]; 3] = [b"qwertyuiop", b"asdfghjkl", b"zxcvbnm"];
    let offsets: [i8; 3] = [0, 1, 3];
    let mut r = 0;
    while r < 3 {
        let row = rows[r];
        let mut c = 0;
        while c < row.len() {
            let idx = (row[c] - b'a') as usize;
            table[idx] = ((4 * c as i8) + offsets[r], r as i8);
            c += 1;
        }
        r += 1;
    }
    table
};

// Quarter-key coordinates for staggered ЙЦУКЕН rows (U+0430..=U+044F + ё).
// Index 0..32 maps 'а'..='я', index 32 maps 'ё'.
const CYRILLIC_TABLE: [(i8, i8); 33] = {
    let mut table = [UNKNOWN; 33];
    // row 0: йцукенгшщзхъ
    let r0: [char; 12] = ['й', 'ц', 'у', 'к', 'е', 'н', 'г', 'ш', 'щ', 'з', 'х', 'ъ'];
    let r1: [char; 11] = ['ф', 'ы', 'в', 'а', 'п', 'р', 'о', 'л', 'д', 'ж', 'э'];
    let r2: [char; 9] = ['я', 'ч', 'с', 'м', 'и', 'т', 'ь', 'б', 'ю'];

    let mut c = 0;
    while c < r0.len() {
        let ch = r0[c];
        let idx = (ch as u32 - 'а' as u32) as usize;
        table[idx] = (4 * c as i8, 0);
        c += 1;
    }
    c = 0;
    while c < r1.len() {
        let ch = r1[c];
        let idx = (ch as u32 - 'а' as u32) as usize;
        table[idx] = (4 * c as i8 + 1, 1);
        c += 1;
    }
    c = 0;
    while c < r2.len() {
        let ch = r2[c];
        let idx = (ch as u32 - 'а' as u32) as usize;
        table[idx] = (4 * c as i8 + 3, 2);
        c += 1;
    }
    // 'ё' is typically top-left above 'й' on standard ЙЦУКЕН keyboards.
    table[32] = (-2, -1);
    table
};

#[inline]
pub fn position(c: char) -> Option<(i32, i32)> {
    let pos = if c.is_ascii_lowercase() {
        ASCII_POS[(c as u8 - b'a') as usize]
    } else if matches!(c, 'а'..='я') {
        CYRILLIC_TABLE[(c as u32 - 'а' as u32) as usize]
    } else if c == 'ё' {
        CYRILLIC_TABLE[32]
    } else {
        return None;
    };
    if pos == UNKNOWN {
        None
    } else {
        Some((i32::from(pos.0), i32::from(pos.1)))
    }
}

#[inline]
pub fn dist_sq(a: char, b: char) -> Option<i32> {
    if a.is_ascii() != b.is_ascii() {
        return None;
    }
    let (x, y) = position(a)?;
    let (u, v) = position(b)?;
    Some((x - u) * (x - u) + 16 * (y - v) * (y - v))
}

#[inline]
pub fn adjacent(a: char, b: char) -> bool {
    if a == b || a.is_ascii() != b.is_ascii() {
        return false;
    }
    match (position(a), position(b)) {
        (Some((x, y)), Some((u, v))) => {
            if y == v {
                x.abs_diff(u) == 4
            } else {
                y.abs_diff(v) == 1 && x.abs_diff(u) < 4
            }
        }
        _ => false,
    }
}

/// Fill a fixed stack buffer with up to `MAX_STACK_CHARS` characters.
#[inline]
pub fn fill_chars(s: &str, buf: &mut [char; MAX_STACK_CHARS]) -> usize {
    let mut n = 0;
    for c in s.chars() {
        if n >= MAX_STACK_CHARS {
            break;
        }
        buf[n] = c;
        n += 1;
    }
    n
}

#[inline]
fn substitution_cost(a: char, b: char, is_first: bool) -> f64 {
    if a == b {
        return 0.0;
    }
    if matches!((a, b), ('е', 'ё') | ('ё', 'е')) {
        return 0.15;
    }
    if matches!(
        (a, b),
        ('и', 'й') | ('й', 'и') | ('ь', 'ъ') | ('ъ', 'ь')
    ) {
        return 0.55;
    }
    if matches!(
        (a, b),
        ('о', 'а') | ('а', 'о') | ('е', 'и') | ('и', 'е')
    ) {
        return 0.90;
    }
    let mut cost = if let Some(d2) = dist_sq(a, b) {
        if adjacent(a, b) {
            0.55 + 0.01 * f64::from(d2)
        } else if d2 <= 64 {
            1.25
        } else {
            1.45
        }
    } else {
        1.45
    };
    if is_first && !adjacent(a, b) {
        cost += 0.20;
    }
    cost
}

#[inline]
fn delete_typed_cost(typed: &[char], i: usize) -> f64 {
    let ch = typed[i];
    if i > 0 && typed[i - 1] == ch {
        return 0.45; // accidental double tap
    }
    let adj_prev = i > 0 && adjacent(typed[i - 1], ch);
    let adj_next = i + 1 < typed.len() && adjacent(ch, typed[i + 1]);
    if adj_prev || adj_next {
        0.65 // fat-finger neighboring key press
    } else {
        1.00
    }
}

#[inline]
fn insert_cand_cost(cand: &[char], j: usize) -> f64 {
    let ch = cand[j];
    if j > 0 && cand[j - 1] == ch {
        return 0.55; // missed double letter
    }
    if j + 1 == cand.len() && ch == 'ь' {
        return 0.60; // omitted Russian trailing soft sign
    }
    0.95
}

/// Optimal Damerau-Levenshtein distance with physical-keyboard weights.
/// Uses stack buffers only (zero heap allocations).
pub fn weighted_edit_cost(typed: &[char], cand: &[char]) -> f64 {
    let n = typed.len().min(MAX_STACK_CHARS);
    let m = cand.len().min(MAX_STACK_CHARS);
    let cols = m + 1;

    let mut prev2 = [0.0_f64; MAX_STACK_CHARS + 1];
    let mut prev = [0.0_f64; MAX_STACK_CHARS + 1];
    let mut curr = [0.0_f64; MAX_STACK_CHARS + 1];

    prev[0] = 0.0;
    for j in 1..=m {
        prev[j] = prev[j - 1] + insert_cand_cost(cand, j - 1);
    }

    for i in 1..=n {
        let tc = typed[i - 1];
        curr[0] = prev[0] + delete_typed_cost(typed, i - 1);
        for j in 1..=m {
            let cc = cand[j - 1];
            let sub = prev[j - 1] + substitution_cost(tc, cc, i == 1 && j == 1);
            let del = prev[j] + delete_typed_cost(typed, i - 1);
            let ins = curr[j - 1] + insert_cand_cost(cand, j - 1);
            let mut best = sub.min(del).min(ins);
            if i >= 2
                && j >= 2
                && tc == cand[j - 2]
                && typed[i - 2] == cc
                && tc != cc
            {
                let trans = prev2[j - 2] + 0.55;
                if trans < best {
                    best = trans;
                }
            }
            curr[j] = best;
        }
        prev2[..cols].copy_from_slice(&prev[..cols]);
        prev[..cols].copy_from_slice(&curr[..cols]);
    }
    prev[m]
}

// ---------------------------------------------------------------------------
// Bi-directional QWERTY <-> ЙЦУКЕН layout conversion
// ---------------------------------------------------------------------------

const EN_LAYOUT: &str = "qwertyuiop[]asdfghjkl;'zxcvbnm,.`QWERTYUIOP{}ASDFGHJKL:\"ZXCVBNM<>~";
const RU_LAYOUT: &str = "йцукенгшщзхъфывапролджэячсмитьбюёЙЦУКЕНГШЩЗХЪФЫВАПРОЛДЖЭЯЧСМИТЬБЮЁ";

pub fn en_to_ru_char(c: char) -> Option<char> {
    let idx = EN_LAYOUT.chars().position(|k| k == c)?;
    RU_LAYOUT.chars().nth(idx)
}

pub fn ru_to_en_char(c: char) -> Option<char> {
    let idx = RU_LAYOUT.chars().position(|k| k == c)?;
    EN_LAYOUT.chars().nth(idx)
}

/// Convert an entire string from QWERTY to ЙЦУКЕН if every character maps to a Cyrillic letter.
pub fn en_to_ru(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len() * 2);
    for c in s.chars() {
        let mapped = en_to_ru_char(c)?;
        if !matches!(mapped, 'а'..='я' | 'ё' | 'А'..='Я' | 'Ё') {
            return None;
        }
        out.push(mapped);
    }
    (!out.is_empty()).then_some(out)
}

/// Convert an entire string from ЙЦУКЕН to QWERTY if every character maps to an ASCII letter.
pub fn ru_to_en(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let mapped = ru_to_en_char(c)?;
        if !mapped.is_ascii_alphabetic() {
            return None;
        }
        out.push(mapped);
    }
    (!out.is_empty()).then_some(out)
}

/// Convert between QWERTY and ЙЦУКЕН depending on the script present in `s`.
pub fn convert_layout(s: &str) -> Option<String> {
    let has_cyr = s
        .chars()
        .any(|c| matches!(c, 'а'..='я' | 'ё' | 'А'..='Я' | 'Ё'));
    let has_ascii = s.chars().any(|c| c.is_ascii());
    if has_cyr {
        ru_to_en(s)
    } else if has_ascii {
        en_to_ru(s)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cost(a: &str, b: &str) -> f64 {
        let mut ab = ['\0'; MAX_STACK_CHARS];
        let mut bb = ['\0'; MAX_STACK_CHARS];
        let an = fill_chars(a, &mut ab);
        let bn = fill_chars(b, &mut bb);
        weighted_edit_cost(&ab[..an], &bb[..bn])
    }

    #[test]
    fn coordinates_and_adjacency_match_layouts() {
        assert!(adjacent('н', 'п') && adjacent('y', 'g'));
        assert!(adjacent('ж', 'д') && adjacent('e', 'r'));
        assert!(!adjacent('т', 'б') && !adjacent('q', 'p'));
        assert!(position('ё').is_some());
        assert_eq!(position('q'), Some((0, 0)));
        assert_eq!(position('a'), Some((1, 1)));
        assert_eq!(position('z'), Some((3, 2)));
        assert_eq!(position('й'), Some((0, 0)));
    }

    #[test]
    fn weighted_costs_reflect_keyboard_physics() {
        assert_eq!(cost("привет", "привет"), 0.0);
        // Adjacent substitution is much cheaper than distant substitution.
        assert!(cost("внтка", "ветка") < cost("вятка", "ветка"));
        // e/yo is very cheap.
        assert!(cost("ежик", "ёжик") < 0.2);
        // Accidental double tap is cheaper than inserting an unrelated letter.
        assert!(cost("приивет", "привет") < cost("призвет", "привет"));
        // Fat-finger extra adjacent key is cheaper than unrelated extra key.
        assert!(cost("приывет", "привет") < cost("приювет", "привет"));
        // Transposition is cheaper than two substitutions.
        assert!(cost("совесм", "совсем") < 0.7);
        // Missing trailing soft sign is cheaper than missing unrelated letter.
        assert!(cost("можеш", "можешь") < cost("можеш", "можеша"));
    }
}
