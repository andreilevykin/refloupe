#![allow(dead_code)]

use iced::keyboard::key::{Code, Physical};
use iced::keyboard::Key;

/// Возвращает канонический латинский символ горячей клавиши (`'a'..='z'`, `'0'..='9'`, `','`, `'-'`, `'='`, `'['`, `']'`),
/// опираясь в первую очередь на физический скан-код клавиши (`Physical::Code`),
/// а при его отсутствии — на логический символ с трансляцией русской раскладки `ЙЦУКЕН -> QWERTY`.
pub fn normalize_shortcut_key(key: &Key, physical: Physical) -> Option<char> {
    if let Physical::Code(code) = physical {
        if let Some(mapped) = map_physical_code(code) {
            return Some(mapped);
        }
    }

    if let Key::Character(ref s) = key {
        let ch = s.chars().next()?;
        return map_logical_char_fallback(ch);
    }

    None
}

pub fn map_physical_code(code: Code) -> Option<char> {
    match code {
        Code::KeyA => Some('a'),
        Code::KeyB => Some('b'),
        Code::KeyC => Some('c'),
        Code::KeyD => Some('d'),
        Code::KeyE => Some('e'),
        Code::KeyF => Some('f'),
        Code::KeyG => Some('g'),
        Code::KeyH => Some('h'),
        Code::KeyI => Some('i'),
        Code::KeyJ => Some('j'),
        Code::KeyK => Some('k'),
        Code::KeyL => Some('l'),
        Code::KeyM => Some('m'),
        Code::KeyN => Some('n'),
        Code::KeyO => Some('o'),
        Code::KeyP => Some('p'),
        Code::KeyQ => Some('q'),
        Code::KeyR => Some('r'),
        Code::KeyS => Some('s'),
        Code::KeyT => Some('t'),
        Code::KeyU => Some('u'),
        Code::KeyV => Some('v'),
        Code::KeyW => Some('w'),
        Code::KeyX => Some('x'),
        Code::KeyY => Some('y'),
        Code::KeyZ => Some('z'),
        Code::Digit0 | Code::Numpad0 => Some('0'),
        Code::Digit1 | Code::Numpad1 => Some('1'),
        Code::Digit2 | Code::Numpad2 => Some('2'),
        Code::Digit3 | Code::Numpad3 => Some('3'),
        Code::Digit4 | Code::Numpad4 => Some('4'),
        Code::Digit5 | Code::Numpad5 => Some('5'),
        Code::Digit6 | Code::Numpad6 => Some('6'),
        Code::Digit7 | Code::Numpad7 => Some('7'),
        Code::Digit8 | Code::Numpad8 => Some('8'),
        Code::Digit9 | Code::Numpad9 => Some('9'),
        Code::Comma => Some(','),
        Code::Minus | Code::NumpadSubtract => Some('-'),
        Code::Equal | Code::NumpadAdd => Some('='),
        Code::BracketLeft => Some('['),
        Code::BracketRight => Some(']'),
        _ => None,
    }
}

pub fn map_logical_char_fallback(ch: char) -> Option<char> {
    let lower = ch.to_lowercase().next().unwrap_or(ch);
    if lower.is_ascii_lowercase()
        || lower.is_ascii_digit()
        || matches!(lower, ',' | '-' | '=' | '[' | ']')
    {
        return Some(lower);
    }

    match lower {
        'й' => Some('q'),
        'ц' => Some('w'),
        'у' => Some('e'),
        'к' => Some('r'),
        'е' => Some('t'),
        'н' => Some('y'),
        'г' => Some('u'),
        'ш' => Some('i'),
        'щ' => Some('o'),
        'з' => Some('p'),
        'х' => Some('['),
        'ъ' => Some(']'),
        'ф' => Some('a'),
        'ы' => Some('s'),
        'в' => Some('d'),
        'а' => Some('f'),
        'п' => Some('g'),
        'р' => Some('h'),
        'о' => Some('j'),
        'л' => Some('k'),
        'д' => Some('l'),
        'я' => Some('z'),
        'ч' => Some('x'),
        'с' => Some('c'),
        'м' => Some('v'),
        'и' => Some('b'),
        'т' => Some('n'),
        'ь' => Some('m'),
        'б' => Some(','),
        '+' => Some('='),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_russian_layout_scancode_and_fallback() {
        let ru_z_key = Key::Character("я".into());
        assert_eq!(
            normalize_shortcut_key(&ru_z_key, Physical::Code(Code::KeyZ)),
            Some('z')
        );
        // При неизвестном/небуквенном физическом коде срабатывает трансляция ЙЦУКЕН -> QWERTY
        assert_eq!(
            normalize_shortcut_key(&ru_z_key, Physical::Code(Code::F12)),
            Some('z')
        );

        let ru_y_key = Key::Character("Н".into());
        assert_eq!(
            normalize_shortcut_key(&ru_y_key, Physical::Code(Code::KeyY)),
            Some('y')
        );
        assert_eq!(map_logical_char_fallback('Н'), Some('y'));

        let ru_comma_key = Key::Character("б".into());
        assert_eq!(
            normalize_shortcut_key(&ru_comma_key, Physical::Code(Code::Comma)),
            Some(',')
        );
        assert_eq!(map_logical_char_fallback('б'), Some(','));
        assert_eq!(map_logical_char_fallback('х'), Some('['));
        assert_eq!(map_logical_char_fallback('ъ'), Some(']'));
    }
}
