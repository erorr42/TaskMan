//! Куда ведёт ярлык `.lnk` (формат MS-SHLLINK, только путь к файлу).

use std::path::{Path, PathBuf};

use windows_sys::Win32::Globalization::{CP_ACP, MultiByteToWideChar};

const HAS_ID_LIST: u32 = 1;
const HAS_LINK_INFO: u32 = 2;

/// `None`, если это не ярлык или он ведёт не на файл на диске.
pub fn target(path: &Path) -> Option<PathBuf> {
    if !path.extension()?.eq_ignore_ascii_case("lnk") {
        return None;
    }
    parse(&std::fs::read(path).ok()?)
}

fn parse(data: &[u8]) -> Option<PathBuf> {
    let u32_at = |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
    if u32_at(0)? != 0x4C {
        return None;
    }
    let flags = u32_at(0x14)?;
    let mut at = 0x4C;
    if flags & HAS_ID_LIST != 0 {
        at += 2 + u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?) as usize;
    }
    if flags & HAS_LINK_INFO == 0 {
        return None;
    }
    let header = u32_at(at + 4)?;
    // Бит 0: путь лежит на обычном диске, а не в сети.
    if u32_at(at + 8)? & 1 == 0 {
        return None;
    }
    let text = if header >= 0x24 {
        let part = |field: usize| {
            let start = at + u32_at(at + field)? as usize;
            let units = data.get(start..)?.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b));
            Some(String::from_utf16_lossy(&units.take_while(|&c| c != 0).collect::<Vec<_>>()))
        };
        part(0x1C)? + &part(0x20)?
    } else {
        let part = |field: usize| {
            let start = at + u32_at(at + field)? as usize;
            let bytes = data.get(start..)?;
            Some(from_ansi(&bytes[..bytes.iter().position(|&b| b == 0)?]))
        };
        part(0x10)? + &part(0x18)?
    };
    (!text.is_empty()).then(|| PathBuf::from(text))
}

fn from_ansi(bytes: &[u8]) -> String {
    let mut wide = vec![0u16; bytes.len()];
    if bytes.is_empty() {
        return String::new();
    }
    let length = bytes.len() as i32;
    // SAFETY: оба буфера имеют указанную длину.
    let count = unsafe {
        MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), length, wide.as_mut_ptr(), length)
    };
    String::from_utf16_lossy(&wide[..count as usize])
}
