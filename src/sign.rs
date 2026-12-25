//! Откуда взялась программа: чья на файле цифровая подпись и не лежит ли он во временной папке.
//!
//! Это подсказка, а не антивирус. Проверка идёт без интернета: отозванную подпись она не заметит.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs::File;
use std::mem::size_of;
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::SystemTime;

use windows_sys::Win32::Foundation::{
    HANDLE, TRUST_E_BAD_DIGEST, TRUST_E_NOSIGNATURE, TRUST_E_PROVIDER_UNKNOWN,
    TRUST_E_SUBJECT_FORM_UNKNOWN,
};
use windows_sys::Win32::Security::Cryptography::Catalog::{
    CATALOG_INFO, CryptCATAdminAcquireContext2, CryptCATAdminCalcHashFromFileHandle2,
    CryptCATAdminEnumCatalogFromHash, CryptCATAdminReleaseCatalogContext,
    CryptCATAdminReleaseContext, CryptCATCatalogInfoFromContext,
};
use windows_sys::Win32::Security::Cryptography::{CERT_NAME_SIMPLE_DISPLAY_TYPE, CertGetNameStringW};
use windows_sys::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_CATALOG_INFO, WINTRUST_DATA, WINTRUST_DATA_0,
    WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_CATALOG, WTD_CHOICE_FILE,
    WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY,
    WTD_UI_NONE, WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

use crate::lang::{say, tr};
use crate::sys::{self, ProcKey, Process};

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub enum Signature {
    /// Файл не удалось прочитать.
    #[default]
    Unknown,
    Valid(Arc<str>),
    /// Подпись есть, но Windows не доверяет тому, кто её поставил.
    Untrusted(Arc<str>),
    Missing,
    /// Файл изменили уже после подписи.
    Broken,
}

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Origin {
    pub signature: Signature,
    pub temporary: bool,
}

/// Насколько стоит присмотреться к программе.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Doubt {
    Unknown,
    None,
    Some,
    Strong,
}

impl Origin {
    pub fn doubt(&self) -> Doubt {
        match (&self.signature, self.temporary) {
            (Signature::Broken, _) | (Signature::Missing | Signature::Untrusted(_), true) => Doubt::Strong,
            (Signature::Missing | Signature::Untrusted(_), false) | (_, true) => Doubt::Some,
            (Signature::Valid(_), false) => Doubt::None,
            (Signature::Unknown, false) => Doubt::Unknown,
        }
    }

    /// Коротко, для столбца.
    pub fn text(&self) -> String {
        let signature = match &self.signature {
            Signature::Unknown => "",
            Signature::Valid(who) => who,
            Signature::Untrusted(_) => tr("Не подтверждена", "Not trusted"),
            Signature::Missing => tr("Нет подписи", "Not signed"),
            Signature::Broken => tr("Файл изменён", "File altered"),
        };
        match (self.temporary, signature) {
            (false, _) => signature.to_owned(),
            (true, "") => tr("Временная папка", "Temporary folder").to_owned(),
            (true, _) => say!("{signature}, временная папка", "{signature}, temporary folder"),
        }
    }

    /// Подробно и с пояснением.
    pub fn explain(&self) -> String {
        let signature = match &self.signature {
            Signature::Unknown => tr("не удалось проверить", "could not be checked").to_owned(),
            Signature::Valid(who) => say!("{who}, файл не изменён", "{who}, the file is unaltered"),
            Signature::Untrusted(who) => say!(
                "{who}, но Windows не может подтвердить, что это действительно они",
                "{who}, but Windows cannot confirm that it is really them"
            ),
            Signature::Missing => tr(
                "нет. Так бывает и у обычных небольших программ",
                "none. This is common for small harmless programs too",
            )
            .to_owned(),
            Signature::Broken => tr(
                "не подходит к файлу: его изменили после подписи. Это подозрительно",
                "does not match the file: it was altered after signing. This is suspicious",
            )
            .to_owned(),
        };
        if !self.temporary {
            return signature;
        }
        say!(
            "{signature}. Файл запущен из временной папки: для установщиков это обычно, для остальных подозрительно",
            "{signature}. The file runs from a temporary folder: normal for installers, suspicious for others"
        )
    }
}

/// Для сортировки: сначала сомнительные, непроверенные в конце.
pub fn order(a: Option<&Origin>, b: Option<&Origin>) -> Ordering {
    let doubt = |o: Option<&Origin>| o.map_or(Doubt::Unknown, Origin::doubt);
    doubt(a).cmp(&doubt(b)).then_with(|| {
        let text = |o: Option<&Origin>| o.map(Origin::text).unwrap_or_default().to_lowercase();
        // Сортировка обычно идёт по убыванию, а имена внутри нужны по алфавиту.
        text(b).cmp(&text(a))
    })
}

type Checked = (ProcKey, Origin);

/// Проверяет файлы в отдельном потоке: большую программу приходится прочитать целиком.
#[derive(Default)]
pub struct Origins {
    worker: Option<(Sender<Vec<ProcKey>>, Receiver<Checked>)>,
    requested: HashSet<ProcKey>,
    found: HashMap<ProcKey, Origin>,
}

impl Origins {
    /// Проверяет новые процессы и забывает закрывшиеся. Пока столбец скрыт, ничего не делает.
    pub fn update(&mut self, ctx: &egui::Context, processes: &[Process], wanted: bool) {
        if !wanted {
            *self = Self::default();
            return;
        }
        let alive: HashSet<ProcKey> = processes.iter().map(|p| p.key).collect();
        self.found.retain(|key, _| alive.contains(key));
        let new: Vec<ProcKey> = alive.difference(&self.requested).copied().collect();
        self.requested = alive;
        if new.is_empty() {
            return;
        }
        let (worker, _) = self.worker.get_or_insert_with(|| {
            let (request, requests) = channel();
            let (done, origins) = channel();
            let ctx = ctx.clone();
            std::thread::spawn(move || work(&ctx, &requests, &done));
            (request, origins)
        });
        let _ = worker.send(new);
    }

    /// `true`, если пришло что-то новое.
    pub fn receive(&mut self) -> bool {
        let Some((_, results)) = &self.worker else { return false };
        let before = self.found.len();
        self.found.extend(results.try_iter());
        self.found.len() != before
    }

    pub fn apply(&self, processes: &mut [Process]) {
        for p in processes {
            p.origin = self.found.get(&p.key).cloned();
        }
    }
}

fn work(ctx: &egui::Context, requests: &Receiver<Vec<ProcKey>>, done: &Sender<Checked>) {
    // SAFETY: меняется приоритет только этого потока.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    // У одной программы бывают десятки процессов. Обновлённый файл проверяется заново.
    let mut cache: HashMap<(String, Option<SystemTime>), Origin> = HashMap::new();
    while let Ok(keys) = requests.recv() {
        for key in keys {
            let Some(path) = sys::image_path(key) else { continue };
            let changed = std::fs::metadata(sys::native_path(&path)).and_then(|m| m.modified()).ok();
            let origin =
                cache.entry((path, changed)).or_insert_with_key(|(path, _)| check(path)).clone();
            // Столбец скрыли: проверять остальное незачем.
            if done.send((key, origin)).is_err() {
                return;
            }
            ctx.request_repaint();
        }
    }
}

pub fn check(path: &str) -> Origin {
    Origin { signature: signature(&sys::native_path(path)), temporary: is_temporary(path) }
}

fn is_temporary(path: &str) -> bool {
    let path = path.to_lowercase();
    let starts = |folder: Option<String>| {
        folder.is_some_and(|f| {
            let f = f.to_lowercase();
            let f = f.trim_end_matches('\\');
            !f.is_empty() && path.strip_prefix(f).is_some_and(|rest| rest.starts_with('\\'))
        })
    };
    path.contains("\\appdata\\local\\temp\\")
        || path.contains("\\$recycle.bin\\")
        || starts(std::env::var("TEMP").ok())
        || starts(std::env::var("WINDIR").ok().map(|w| format!("{w}\\Temp")))
}

fn signature(path: &str) -> Signature {
    let Ok(file) = File::open(path) else { return Signature::Unknown };
    let wide_path = wide(path);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: wide_path.as_ptr(),
        hFile: file.as_raw_handle(),
        pgKnownSubject: null_mut(),
    };
    match verify(WTD_CHOICE_FILE, WINTRUST_DATA_0 { pFile: &mut info }) {
        // Подписи большинства программ самой Windows лежат отдельно, в каталогах.
        Signature::Missing => ["SHA256", "SHA1"]
            .into_iter()
            .find_map(|hash| in_catalogs(&file, &wide_path, hash))
            .unwrap_or(Signature::Missing),
        found => found,
    }
}

fn in_catalogs(file: &File, path: &[u16], hash_name: &str) -> Option<Signature> {
    let handle: HANDLE = file.as_raw_handle();
    let hash_name = wide(hash_name);
    let mut admin = 0;
    // SAFETY: строки завершены нулём, размеры буферов настоящие, всё открытое закрывается здесь же.
    unsafe {
        if CryptCATAdminAcquireContext2(&mut admin, null(), hash_name.as_ptr(), null(), 0) == 0 {
            return None;
        }
        let mut hash = [0u8; 64];
        let mut size = hash.len() as u32;
        let mut result = None;
        if CryptCATAdminCalcHashFromFileHandle2(admin, handle, &mut size, hash.as_mut_ptr(), 0) != 0 {
            let catalog =
                CryptCATAdminEnumCatalogFromHash(admin, hash.as_ptr(), size, 0, null_mut());
            if catalog != 0 {
                let mut about = CATALOG_INFO {
                    cbStruct: size_of::<CATALOG_INFO>() as u32,
                    wszCatalogFile: [0; 260],
                };
                if CryptCATCatalogInfoFromContext(catalog, &mut about, 0) != 0 {
                    let hash = &mut hash[..size as usize];
                    let tag: String = hash.iter().map(|b| format!("{b:02X}")).collect();
                    let tag = wide(&tag);
                    let mut info = WINTRUST_CATALOG_INFO {
                        cbStruct: size_of::<WINTRUST_CATALOG_INFO>() as u32,
                        pcwszCatalogFilePath: about.wszCatalogFile.as_ptr(),
                        pcwszMemberTag: tag.as_ptr(),
                        pcwszMemberFilePath: path.as_ptr(),
                        hMemberFile: handle,
                        pbCalculatedFileHash: hash.as_mut_ptr(),
                        cbCalculatedFileHash: size,
                        hCatAdmin: admin,
                        ..Default::default()
                    };
                    result = Some(verify(WTD_CHOICE_CATALOG, WINTRUST_DATA_0 { pCatalog: &mut info }));
                }
                CryptCATAdminReleaseCatalogContext(admin, catalog, 0);
            }
        }
        CryptCATAdminReleaseContext(admin, 0);
        result
    }
}

fn verify(kind: u32, what: WINTRUST_DATA_0) -> Signature {
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: kind,
        Anonymous: what,
        dwStateAction: WTD_STATEACTION_VERIFY,
        // Программа не выходит в интернет, поэтому и Windows не должна делать это ради неё.
        dwProvFlags: WTD_REVOCATION_CHECK_NONE | WTD_CACHE_ONLY_URL_RETRIEVAL,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: структуры живы до конца функции, состояние закрывается вторым вызовом.
    unsafe {
        let status = WinVerifyTrust(null_mut(), &mut action, (&raw mut data).cast::<c_void>());
        let who = signer(data.hWVTStateData);
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(null_mut(), &mut action, (&raw mut data).cast::<c_void>());
        match status {
            0 => Signature::Valid(who.unwrap_or_else(|| tr("Неизвестно кто", "Unknown signer").into())),
            TRUST_E_NOSIGNATURE | TRUST_E_SUBJECT_FORM_UNKNOWN | TRUST_E_PROVIDER_UNKNOWN => {
                Signature::Missing
            }
            TRUST_E_BAD_DIGEST => Signature::Broken,
            _ => who.map_or(Signature::Missing, Signature::Untrusted),
        }
    }
}

/// # Safety
/// `state` — состояние, полученное от `WinVerifyTrust` и ещё не закрытое.
unsafe fn signer(state: HANDLE) -> Option<Arc<str>> {
    // SAFETY: каждый указатель проверяется, все они принадлежат открытому состоянию.
    unsafe {
        let data = WTHelperProvDataFromStateData(state);
        if data.is_null() {
            return None;
        }
        let signer = WTHelperGetProvSignerFromChain(data, 0, 0, 0);
        if signer.is_null() || (*signer).csCertChain == 0 || (*signer).pasCertChain.is_null() {
            return None;
        }
        let certificate = (*(*signer).pasCertChain).pCert;
        if certificate.is_null() {
            return None;
        }
        let mut name = [0u16; 256];
        let size = name.len() as u32;
        let kind = CERT_NAME_SIMPLE_DISPLAY_TYPE;
        // Длина вместе с завершающим нулём.
        let length = CertGetNameStringW(certificate, kind, 0, null(), name.as_mut_ptr(), size);
        let name = String::from_utf16_lossy(&name[..(length as usize).saturating_sub(1)]);
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        (!name.is_empty()).then(|| name.into())
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_signed_unsigned_and_altered_apart() {
        let windir = std::env::var("WINDIR").unwrap();
        // Подпись Блокнота лежит в каталоге, у Проводника она внутри файла.
        for name in ["System32\\notepad.exe", "explorer.exe"] {
            let origin = check(&format!("{windir}\\{name}"));
            let Signature::Valid(who) = &origin.signature else { panic!("{name}: {origin:?}") };
            assert!(who.starts_with("Microsoft"), "{who}");
            assert_eq!(origin.doubt(), Doubt::None);
        }
        assert_eq!(signature("C:\\нет такого.exe"), Signature::Unknown);

        let folder = crate::locks::tests::Folder::new("sign");
        let own = std::env::current_exe().unwrap();
        assert_eq!(signature(&own.to_string_lossy()), Signature::Missing);

        let mut bytes = std::fs::read(format!("{windir}\\explorer.exe")).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xFF;
        let altered = folder.0.join("explorer.exe");
        std::fs::write(&altered, bytes).unwrap();
        let origin = check(&altered.to_string_lossy());
        assert_eq!(origin.signature, Signature::Broken);
        assert_eq!(origin.doubt(), Doubt::Strong);
    }

    #[test]
    fn notices_temporary_folder() {
        assert!(is_temporary("C:\\Users\\Кто-то\\AppData\\Local\\Temp\\a\\setup.exe"));
        assert!(is_temporary("D:\\$RECYCLE.BIN\\S-1\\a.exe"));
        let windir = std::env::var("WINDIR").unwrap();
        assert!(is_temporary(&format!("{}\\TEMP\\a.exe", windir.to_uppercase())));
        assert!(!is_temporary(&format!("{windir}\\Temporary\\a.exe")));
        assert!(!is_temporary("C:\\Program Files\\Temp Tools\\a.exe"));
    }

    #[test]
    fn doubtful_programs_come_first() {
        let origin = |signature, temporary| Some(Origin { signature, temporary });
        let mut list = [
            origin(Signature::Valid("Б".into()), false),
            None,
            origin(Signature::Missing, false),
            origin(Signature::Valid("А".into()), false),
            origin(Signature::Missing, true),
        ];
        list.sort_by(|a, b| order(b.as_ref(), a.as_ref()));
        let texts = list.map(|o| o.map_or("?".into(), |o| o.text()));
        assert_eq!(texts, ["Нет подписи, временная папка", "Нет подписи", "А", "Б", "?"]);
    }

    /// Сколько занимает проверка всех программ: cargo test --release -- --ignored --nocapture checks_all
    #[test]
    #[ignore = "печать, а не проверка"]
    fn checks_all() {
        let mut paths: Vec<String> = sys::Collector::new().sample().unwrap().processes
            .iter().filter_map(|p| sys::image_path(p.key)).collect();
        paths.sort();
        paths.dedup();
        let start = std::time::Instant::now();
        for path in &paths {
            let start = std::time::Instant::now();
            let origin = check(path);
            println!("{:>6} мс  {:?} {}  {}", start.elapsed().as_millis(), origin.doubt(), origin.text(),
                path.rsplit('\\').next().unwrap());
        }
        println!("файлов {}, всего {:?}", paths.len(), start.elapsed());
    }
}
