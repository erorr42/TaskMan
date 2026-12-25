//! Язык интерфейса: русский или английский. Меняется на ходу, без перезапуска.

use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;

/// Надпись на двух языках.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Text(pub &'static str, pub &'static str);

impl Text {
    pub fn get(self) -> &'static str {
        if is_english() { self.1 } else { self.0 }
    }
}

pub fn tr(russian: &'static str, english: &'static str) -> &'static str {
    Text(russian, english).get()
}

/// Как `format!`, но шаблонов два: русский и английский.
macro_rules! say {
    ($russian:literal, $english:literal $(, $value:expr)* $(,)?) => {
        if crate::lang::is_english() {
            format!($english $(, $value)*)
        } else {
            format!($russian $(, $value)*)
        }
    };
}
pub(crate) use say;

/// Русский, если на нём сама Windows, иначе английский.
pub fn windows_is_english() -> bool {
    const RUSSIAN: u16 = 0x19;
    // SAFETY: функция без условий. Младшие 10 бит — язык без страны.
    !cfg!(test) && unsafe { GetUserDefaultUILanguage() } & 0x3ff != RUSSIAN
}

pub use chosen::{is_english, set_english};

#[cfg(not(test))]
mod chosen {
    use std::sync::atomic::{AtomicBool, Ordering};

    static ENGLISH: AtomicBool = AtomicBool::new(false);

    pub fn is_english() -> bool {
        ENGLISH.load(Ordering::Relaxed)
    }

    pub fn set_english(on: bool) {
        ENGLISH.store(on, Ordering::Relaxed);
    }
}

/// Тесты идут одновременно, поэтому у каждого свой язык.
#[cfg(test)]
mod chosen {
    use std::cell::Cell;

    thread_local! {
        static ENGLISH: Cell<bool> = const { Cell::new(false) };
    }

    pub fn is_english() -> bool {
        ENGLISH.get()
    }

    pub fn set_english(on: bool) {
        ENGLISH.set(on);
    }
}
