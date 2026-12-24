//! Saved connections of this app, and the read-only import from the Electron apps.

use crate::auth::Credential;
use crate::endpoint::Endpoint;
use crate::error::{Error, Result};
use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    pub id: String,
    pub label: String,
    pub endpoint: Endpoint,
    /// `None` when there is none or it cannot be opened on this PC: ask for the sign-in again.
    pub credential: Credential,
    /// The profile used last here.
    pub profile: Option<String>,
}

impl Connection {
    pub fn new(label: impl Into<String>, endpoint: Endpoint, credential: Credential) -> Self {
        Connection { id: uuid::Uuid::new_v4().to_string(), label: label.into(), endpoint, credential, profile: None }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct File {
    version: u32,
    last_used: Option<String>,
    connections: Vec<Saved>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    id: String,
    label: String,
    base: String,
    accept_invalid_certs: bool,
    profile: Option<String>,
    /// Base64 of the protected [`Secret`].
    secret: String,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Secret {
    credential: Credential,
    headers: Vec<(String, String)>,
}

fn seal(connection: &Connection) -> Result<Saved> {
    let secret = Secret { credential: connection.credential.clone(), headers: connection.endpoint.headers.clone() };
    let secret = serde_json::to_vec(&secret).map_err(|e| Error::Storage(e.to_string()))?;
    let secret = protect(&secret).ok_or_else(|| Error::Storage("Windows could not encrypt the sign-in".into()))?;
    Ok(Saved {
        id: connection.id.clone(),
        label: connection.label.clone(),
        base: connection.endpoint.base.clone(),
        accept_invalid_certs: connection.endpoint.accept_invalid_certs,
        profile: connection.profile.clone(),
        secret: BASE64_STANDARD.encode(secret),
    })
}

pub struct Store {
    path: PathBuf,
    file: Mutex<File>,
}

impl Store {
    pub fn open(dir: impl Into<PathBuf>) -> Result<Store> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(failed)?;
        let path = dir.join("connections.json");
        let file = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).or_else(|_| {
                // Keep a damaged file for a look at it, and start again.
                fs::rename(&path, path.with_extension("damaged")).map_err(failed)?;
                Ok(File::default())
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => File::default(),
            Err(error) => return Err(failed(error)),
        };
        Ok(Store { path, file: Mutex::new(file) })
    }

    pub fn list(&self) -> Vec<Connection> {
        self.file.lock().connections.iter().filter_map(open_saved).collect()
    }

    /// Adds the connection, or replaces the one with the same id.
    pub fn save(&self, connection: &Connection) -> Result<()> {
        let saved = seal(connection)?;
        self.edit(|file| match file.connections.iter_mut().find(|c| c.id == saved.id) {
            Some(old) => *old = saved,
            None => file.connections.push(saved),
        })
    }

    /// Writes a renewed sign-in. A connection that was removed in the meantime stays removed.
    pub fn renew(&self, connection: &Connection) -> Result<()> {
        let saved = seal(connection)?;
        self.edit(|file| {
            if let Some(old) = file.connections.iter_mut().find(|c| c.id == saved.id) {
                old.secret = saved.secret;
            }
        })
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        self.edit(|file| {
            file.connections.retain(|c| c.id != id);
            file.last_used.take_if(|last| last == id);
        })
    }

    pub fn last_used(&self) -> Option<String> {
        self.file.lock().last_used.clone()
    }

    pub fn set_last_used(&self, id: &str) -> Result<()> {
        self.edit(|file| file.last_used = Some(id.to_owned()))
    }

    /// Changes the list on disk first, so memory never claims something that was not saved.
    fn edit(&self, change: impl FnOnce(&mut File)) -> Result<()> {
        let mut file = self.file.lock();
        let mut next = file.clone();
        change(&mut next);
        next.version = 1;
        let json = serde_json::to_vec_pretty(&next).map_err(|e| Error::Storage(e.to_string()))?;
        write_private(&self.path, &json).map_err(failed)?;
        *file = next;
        Ok(())
    }
}

fn failed(error: std::io::Error) -> Error {
    Error::Storage(error.to_string())
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temp = path.with_extension("tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temp, path)
}

fn open_saved(saved: &Saved) -> Option<Connection> {
    let mut endpoint = Endpoint::parse(&saved.base).ok()?;
    endpoint.accept_invalid_certs = saved.accept_invalid_certs;
    let bytes = BASE64_STANDARD.decode(&saved.secret).ok().and_then(|bytes| unprotect(&bytes));
    let secret: Secret = bytes.and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
    Some(Connection {
        id: saved.id.clone(),
        label: saved.label.clone(),
        endpoint: Endpoint { headers: secret.headers, ..endpoint },
        credential: secret.credential,
        profile: saved.profile.clone(),
    })
}

#[cfg(windows)]
use dpapi::{protect, unprotect};

/// Other systems rely on the file mode.
#[cfg(not(windows))]
fn protect(data: &[u8]) -> Option<Vec<u8>> {
    Some(data.to_vec())
}

#[cfg(not(windows))]
fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
    Some(data.to_vec())
}

/// Data only the current Windows user can open.
#[cfg(windows)]
mod dpapi {
    #![allow(unsafe_code)]
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    pub fn protect(data: &[u8]) -> Option<Vec<u8>> {
        let (input, mut output) = (blob(data)?, EMPTY);
        // SAFETY: both blobs outlive the call, the optional arguments are null, `input` is only read.
        let ok =
            unsafe { CryptProtectData(&input, null(), null(), null(), null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output) };
        take(ok, output)
    }

    pub fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
        let (input, mut output) = (blob(data)?, EMPTY);
        // SAFETY: as in `protect`.
        let ok = unsafe {
            CryptUnprotectData(&input, null_mut(), null(), null(), null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        };
        take(ok, output)
    }

    const EMPTY: CRYPT_INTEGER_BLOB = CRYPT_INTEGER_BLOB { cbData: 0, pbData: null_mut() };

    fn blob(data: &[u8]) -> Option<CRYPT_INTEGER_BLOB> {
        Some(CRYPT_INTEGER_BLOB { cbData: data.len().try_into().ok()?, pbData: data.as_ptr().cast_mut() })
    }

    fn take(ok: i32, output: CRYPT_INTEGER_BLOB) -> Option<Vec<u8>> {
        if ok == 0 || output.pbData.is_null() {
            return None;
        }
        // SAFETY: on success Windows filled `output` with a LocalAlloc buffer of that length, which is ours to free.
        unsafe {
            let data = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            LocalFree(output.pbData.cast());
            Some(data)
        }
    }
}

/// Remote connections saved by "Hermes" and "Hermes Light" (Electron), the preferred one first.
/// Only reads. `appdata` is `%APPDATA%`.
pub fn importable(appdata: &Path) -> Vec<Connection> {
    let users: Vec<PathBuf> = ["HermesLight", "Hermes Light", "Hermes"].iter().map(|name| appdata.join(name)).collect();
    let keys: Vec<Vec<u8>> = users.iter().filter_map(|dir| safe_storage_key(dir)).collect();
    let open = |envelope: &Value| open_envelope(envelope, &keys);

    if let Some(root) = hermes_root(appdata)
        && let Some(list) = read_json(&root.join("gateway-connections.json"))
    {
        let tokens = read_json(&root.join("gateway-connection-tokens.json")).unwrap_or_default();
        return import_list(&list, &tokens, &open);
    }
    for dir in &users {
        // Here a login is an envelope around JSON, by address.
        let mut tokens = serde_json::json!({"unbound": {}});
        for (base, envelope) in
            read_json(&dir.join("native-oauth-tokens.json")).iter().flat_map(Value::as_object).flatten()
        {
            if let Some(login) = open(envelope).and_then(|json| serde_json::from_str::<Value>(&json).ok()) {
                tokens["unbound"][base] = login;
            }
        }
        let found = match (read_json(&dir.join("connections.json")), read_json(&dir.join("connection.json"))) {
            (Some(list), _) => import_list(&list, &tokens, &open),
            (None, Some(old)) if old["mode"] == "remote" => {
                import_row(&old["remote"], &tokens, &open).into_iter().collect()
            }
            _ => Vec::new(),
        };
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

type Opener<'a> = &'a dyn Fn(&Value) -> Option<String>;

fn import_list(list: &Value, tokens: &Value, open: Opener) -> Vec<Connection> {
    let preferred = if list["launchMode"] == "last-used" { &list["lastUsed"] } else { &list["primary"] };
    let rows = list["connections"].as_array().map_or(&[][..], Vec::as_slice);
    let mut rows: Vec<&Value> = rows.iter().filter(|row| row["kind"] == "remote").collect();
    rows.sort_by_key(|row| preferred.is_null() || row["id"] != *preferred);
    rows.into_iter().filter_map(|row| import_row(row, tokens, open)).collect()
}

fn import_row(row: &Value, tokens: &Value, open: Opener) -> Option<Connection> {
    let mut endpoint = Endpoint::parse(row["url"].as_str()?).ok()?;
    let headers = row["headers"].as_object().into_iter().flatten();
    let headers = headers.filter_map(|(name, value)| Some((name.clone(), open(value)?))).collect();
    if let Ok(complete) = endpoint.clone().with_headers(headers) {
        endpoint = complete;
    }
    let credential = if row["authMode"] == "oauth" {
        let bound = row["id"].as_str().and_then(|id| tokens["tokens"].get(id));
        bound.or_else(|| tokens["unbound"].get(&endpoint.base)).and_then(import_login)
    } else {
        open(&row["token"]).filter(|token| !token.is_empty()).map(Credential::Token)
    };
    let label = row["label"].as_str().filter(|label| !label.is_empty()).unwrap_or(endpoint.host()).to_owned();
    Some(Connection::new(label, endpoint, credential.unwrap_or_default()))
}

/// Only `basic` logins may be shared. Other providers rotate the refresh token, and two apps with
/// the same one would sign each other out.
fn import_login(login: &Value) -> Option<Credential> {
    let field = |name: &str| login[name].as_str().map(str::to_owned);
    (login["provider"] == "basic").then_some(())?;
    Some(Credential::Bearer {
        access: field("accessToken")?,
        refresh: field("refreshToken")?,
        provider: "basic".into(),
        expires_at: login["expiresAt"].as_i64().unwrap_or_default(),
        user: field("userId").unwrap_or_default(),
        login_id: field("loginId"),
    })
}

fn read_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

fn open_envelope(envelope: &Value, keys: &[Vec<u8>]) -> Option<String> {
    let value = envelope["value"].as_str()?;
    match envelope["encoding"].as_str() {
        None | Some("plain") => Some(value.to_owned()),
        Some("safeStorage") => {
            let sealed = BASE64_STANDARD.decode(value).ok()?;
            keys.iter().find_map(|key| open_safe_storage(&sealed, key))
        }
        Some(_) => None,
    }
}

/// Chromium's format: `v10`, 12 bytes nonce, AES-256-GCM ciphertext with its tag.
fn open_safe_storage(sealed: &[u8], key: &[u8]) -> Option<String> {
    use ring::aead;
    let (nonce, sealed) = sealed.strip_prefix(b"v10")?.split_at_checked(aead::NONCE_LEN)?;
    let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, key).ok()?);
    let nonce = aead::Nonce::try_assume_unique_for_key(nonce).ok()?;
    let mut buffer = sealed.to_vec();
    let plain = key.open_in_place(nonce, aead::Aad::empty(), &mut buffer).ok()?;
    String::from_utf8(plain.to_vec()).ok()
}

/// The key Electron keeps, wrapped by DPAPI, in `Local State` of its data folder.
fn safe_storage_key(user_data: &Path) -> Option<Vec<u8>> {
    let state = read_json(&user_data.join("Local State"))?;
    let wrapped = BASE64_STANDARD.decode(state["os_crypt"]["encrypted_key"].as_str()?).ok()?;
    unprotect(wrapped.strip_prefix(b"DPAPI")?)
}

/// The data folder of a Hermes installation, where newer Electron versions keep the shared list.
fn hermes_root(appdata: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let registry = || windows_registry::CURRENT_USER.open("Environment").ok()?.get_string("HERMES_HOME").ok();
        let home = std::env::var("HERMES_HOME").ok().or_else(registry).filter(|home| !home.trim().is_empty());
        if let Some(home) = home {
            let home = PathBuf::from(home);
            let profiles = home.parent().filter(|parent| parent.ends_with("profiles")).and_then(Path::parent);
            return Some(profiles.map(Path::to_path_buf).unwrap_or(home));
        }
        let local = std::env::var_os("LOCALAPPDATA").map(|local| PathBuf::from(local).join("hermes"));
        if let Some(local) = local.filter(|local| local.is_dir()) {
            return Some(local);
        }
        if let Some(old) = std::env::var_os("USERPROFILE").map(|user| PathBuf::from(user).join(".hermes"))
            && old.is_dir()
        {
            return Some(old);
        }
    }
    Some(appdata.parent()?.join("Local").join("hermes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// An own folder below the system's temporary one, removed at the end.
    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Folder {
            let path = std::env::temp_dir().join(format!("hermes-client-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Folder(path)
        }

        fn write(&self, path: &str, content: &Value) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, format!("\u{feff}{content}")).unwrap();
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn login() -> Credential {
        Credential::Bearer {
            access: "AT".into(),
            refresh: "RT".into(),
            provider: "basic".into(),
            expires_at: 1_798_094_483,
            user: "tester".into(),
            login_id: None,
        }
    }

    #[test]
    fn round_trip() {
        let folder = Folder::new();
        let store = Store::open(&folder.0).unwrap();
        assert!(store.list().is_empty());
        let headers = vec![("CF-Access-Client-Secret".to_owned(), "sec".to_owned())];
        let mut endpoint = Endpoint::parse("https://hln.test:18773/hermes").unwrap().with_headers(headers).unwrap();
        endpoint.accept_invalid_certs = true;
        let mut first = Connection::new("Home", endpoint, login());
        first.profile = Some("work".into());
        let second =
            Connection::new("Office", Endpoint::parse("office:9119").unwrap(), Credential::Token("tok".into()));
        store.save(&first).unwrap();
        store.save(&second).unwrap();
        store.set_last_used(&second.id).unwrap();
        first.label = "Home server".into();
        store.save(&first).unwrap();

        let again = Store::open(&folder.0).unwrap();
        assert_eq!(again.list(), [first.clone(), second.clone()]);
        assert_eq!(again.last_used(), Some(second.id.clone()));
        again.remove(&second.id).unwrap();
        assert_eq!((again.list().len(), again.last_used()), (1, None));
        again.renew(&second).unwrap();
        assert_eq!(again.list().len(), 1, "a renewed sign-in does not bring a removed server back");
        first.credential = Credential::Token("new".into());
        again.renew(&first).unwrap();
        assert_eq!(again.list(), [first.clone()]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(folder.0.join("connections.json")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        #[cfg(windows)]
        {
            let file = fs::read(folder.0.join("connections.json")).unwrap();
            let saved: File = serde_json::from_slice(&file).unwrap();
            let sealed = BASE64_STANDARD.decode(&saved.connections[0].secret).unwrap();
            assert!(!sealed.windows(6).any(|part| part == b"tester"));
        }
    }

    #[test]
    fn a_damaged_file_is_kept_aside() {
        let folder = Folder::new();
        fs::write(folder.0.join("connections.json"), "{ not json").unwrap();
        assert!(Store::open(&folder.0).unwrap().list().is_empty());
        assert_eq!(fs::read_to_string(folder.0.join("connections.damaged")).unwrap(), "{ not json");
    }

    #[test]
    fn a_secret_that_cannot_be_opened_asks_for_the_sign_in() {
        let saved = Saved { id: "1".into(), base: "http://host:1".into(), secret: "AAAA".into(), ..Saved::default() };
        assert_eq!(open_saved(&saved).unwrap().credential, Credential::None);
    }

    fn seal(plain: &str, key: &[u8; 32]) -> String {
        use ring::aead;
        let nonce = [7; 12];
        let sealing = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, key).unwrap());
        let mut data = plain.as_bytes().to_vec();
        sealing
            .seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(nonce), aead::Aad::empty(), &mut data)
            .unwrap();
        BASE64_STANDARD.encode([b"v10".as_slice(), &nonce, &data].concat())
    }

    #[test]
    fn safe_storage_values_open_with_the_right_key_only() {
        let key = [3; 32];
        let envelope = json!({"encoding":"safeStorage","value":seal("한글 token", &key)});
        assert_eq!(BASE64_STANDARD.decode(seal("a", &key)).unwrap().len(), 32); // as recorded from Electron
        assert_eq!(open_envelope(&envelope, &[vec![9; 32], key.to_vec()]), Some("한글 token".into()));
        assert_eq!(open_envelope(&envelope, &[vec![9; 32]]), None);
        for broken in ["", "!!", "djEw", "djEwAAAA"] {
            assert_eq!(open_envelope(&json!({"encoding":"safeStorage","value":broken}), &[key.to_vec()]), None);
        }
    }

    #[test]
    fn imports_the_shared_list() {
        let folder = Folder::new();
        folder.write("Local/hermes/gateway-connections.json", &json!({
            "version":2,"primary":"behind-access","launchMode":"primary","lastUsed":"home-server","connections":[
                {"id":"local","kind":"local","label":"This device"},
                {"id":"home-server","kind":"remote","label":"Home server","url":"http://192.168.0.5:9119","authMode":"token",
                 "token":{"encoding":"plain","value":"tok"}},
                {"id":"sso","kind":"remote","label":"","url":"https://sso.example/","authMode":"oauth"},
                {"id":"behind-access","kind":"remote","label":"Behind Access","url":"https://hln.test:18773/hermes","authMode":"oauth",
                 "headers":{"CF-Access-Client-Id":{"value":"id.access"}}}]}));
        folder.write("Local/hermes/gateway-connection-tokens.json", &json!({
            "tokens":{"behind-access":{"accessToken":"AT","refreshToken":"RT","expiresAt":1798094483,"provider":"basic","userId":"tester"}},
            "unbound":{"https://sso.example":{"accessToken":"A","refreshToken":"R","provider":"nous"}}}));
        let found = importable(&folder.0.join("Roaming"));
        let labels: Vec<_> = found.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, ["Behind Access", "Home server", "sso.example"]);
        assert_eq!(found[0].credential, login());
        assert_eq!(found[0].endpoint.headers, [("CF-Access-Client-Id".to_owned(), "id.access".to_owned())]);
        assert_eq!(found[1].credential, Credential::Token("tok".into()));
        assert_eq!(found[2].credential, Credential::None); // a rotating login is not shared
    }

    #[cfg(not(windows))] // `unprotect` is the identity here, so a test can wrap the key itself
    #[test]
    fn imports_an_old_encrypted_file() {
        let (folder, key) = (Folder::new(), [5; 32]);
        let wrapped = BASE64_STANDARD.encode([b"DPAPI".as_slice(), &key].concat());
        folder.write("Roaming/HermesLight/Local State", &json!({"os_crypt":{"encrypted_key":wrapped}}));
        folder.write("Roaming/HermesLight/connection.json", &json!({"mode":"remote","profiles":{},"remote":{
            "url":"https://old.example:9119","authMode":"token","token":{"encoding":"safeStorage","value":seal("old token", &key)}}}));
        let found = importable(&folder.0.join("Roaming"));
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].label.as_str(), &found[0].credential),
            ("old.example:9119", &Credential::Token("old token".into()))
        );

        folder.write("Roaming/HermesLight/Local State", &json!({}));
        assert_eq!(importable(&folder.0.join("Roaming"))[0].credential, Credential::None);
    }

    /// Real Electron output. DPAPI opens it only for the Windows user who made it, so the file is given
    /// by hand: `HLN_ELECTRON_SAMPLE` names spec/fixtures/connection-safestorage-wine.json.
    #[cfg(windows)]
    #[test]
    fn opens_values_recorded_from_electron() {
        let Ok(path) = std::env::var("HLN_ELECTRON_SAMPLE") else {
            return;
        };
        let sample = read_json(Path::new(&path)).unwrap();
        let folder = Folder::new();
        folder.write("Roaming/HermesLight/Local State", &sample["Local State"]);
        let key = safe_storage_key(&folder.0.join("Roaming/HermesLight")).unwrap();
        for sample in sample["electron"]["samples"].as_array().unwrap() {
            let envelope = json!({"encoding":"safeStorage","value":sample["b64"]});
            assert_eq!(open_envelope(&envelope, std::slice::from_ref(&key)).as_deref(), sample["plain"].as_str());
        }
    }

    #[test]
    fn nothing_to_import() {
        assert!(importable(Path::new("/nonexistent/Roaming")).is_empty());
    }
}
