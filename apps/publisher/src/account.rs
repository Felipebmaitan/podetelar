//! Browser OAuth completion is polled with a native-held proof; only PodeTelar credentials are saved.
use anyhow::{Context, Result, ensure};
use base64::Engine;
use reqwest::{Client as Http, redirect::Policy};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
pub const DEFAULT_SERVER: &str = "https://stream.maitan.me";
pub const USER_AGENT: &str = concat!("PodeTelar/", env!("CARGO_PKG_VERSION"));
const CONFIG_REFRESH_INTERVAL: Duration = Duration::from_secs(120);
const SESSION_REFRESH_INTERVAL: Duration = Duration::from_secs(20);
#[derive(Clone)]
pub struct Credential {
    pub server: String,
    token: String,
}
impl Credential {
    pub fn for_server(&self, server: &str) -> Option<&str> {
        (self.server == server).then_some(self.token.as_str())
    }
    pub fn authorize(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request.bearer_auth(&self.token)
    }
}
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub session_id: String,
    pub user_id: String,
    pub display_name: String,
    pub expires_at: u64,
}
#[derive(Clone)]
pub struct State {
    pub server: String,
    pub account: Option<Account>,
    pub credential: Option<Credential>,
    pub busy: bool,
    pub error: String,
    pub available: bool,
    attempt_generation: u64,
}
impl Default for State {
    fn default() -> Self {
        Self {
            server: DEFAULT_SERVER.into(),
            account: None,
            credential: None,
            busy: false,
            error: String::new(),
            available: false,
            attempt_generation: 0,
        }
    }
}
enum Command {
    SignIn(String, u64),
    SignOut,
    Cancel,
}
pub struct Client {
    state: Arc<Mutex<State>>,
    commands: Option<mpsc::Sender<Command>>,
    browser: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
}
impl Client {
    pub fn new() -> Self {
        let server = crate::settings::login_server().unwrap_or_else(|| DEFAULT_SERVER.into());
        let state = Arc::new(Mutex::new(State {
            server: server.clone(),
            ..Default::default()
        }));
        let browser = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let shared = state.clone();
        let launch = browser.clone();
        let stopped = stop.clone();
        std::thread::Builder::new().name("podetelar-discord".into()).spawn(move||{
            let Ok(runtime)=tokio::runtime::Builder::new_current_thread().enable_all().build()else{return;};
            runtime.block_on(async move{
                let Ok(http)=Http::builder().user_agent(USER_AGENT).redirect(Policy::none()).timeout(Duration::from_secs(8)).build()else{return;};
                let mut server=server;let mut credential=match load(&server){Ok(value)=>value,Err(_)=>{set_error(&shared,"Could not read remembered Discord login from local credential storage.");None}};let mut pending:Option<(String,String,Instant,u64)>=None;let mut next=Instant::now();
                let mut next_config = Instant::now();
                while !stopped.load(Ordering::Acquire){
                    if let Ok(command)=rx.try_recv(){
                        match command{
                            Command::SignIn(target, generation)=>{
                                if !shared.lock().is_ok_and(|s| s.attempt_generation == generation) { continue; }
                                if !crate::admission::valid_server(&target)||target.len()>2048{set_error(&shared,"Choose a valid HTTPS PodeTelar server.");continue;}
                                if credential.as_ref().is_some_and(|c|c.server!=target){set_error(&shared,"Disconnect the current Discord account before changing servers.");continue;}
                                let changed_server = server != target;
                                server=target;pending=None;let _=crate::settings::save_login_server(&server);
                                if changed_server {
                                    next_config = Instant::now();
                                }
                                update(&shared,|s|{
                                    s.server=server.clone();s.busy=true;s.error.clear();
                                    if changed_server { s.available = false; }
                                });
                                let proof=base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8;32]>());let challenge=format!("{:x}",Sha256::digest(proof.as_bytes()));
                                let result=async{
                                    let response=http.post(format!("{server}/api/auth/discord/start")).header("Origin",&server).json(&serde_json::json!({"challenge":challenge})).send().await?;
                                    let response=checked(response).await?;
                                    #[derive(Deserialize)]#[serde(rename_all="camelCase")]struct Start{request_id:String,authorization_url:String}
                                    let start:Start=serde_json::from_slice(&response)?;let url=url::Url::parse(&start.authorization_url)?;
                                    ensure!(url.origin().ascii_serialization()==server&&url.path()=="/api/auth/discord/authorize"&&url.username().is_empty()&&url.password().is_none(),"Invalid login URL.");
                                    Ok::<_,anyhow::Error>(start)
                                }.await;
                                update(&shared, |state| {
                                    if state.attempt_generation != generation { return; }
                                    match result {
                                        Ok(start) => {
                                            pending = Some((start.request_id, proof, Instant::now() + Duration::from_secs(300), generation));
                                            if let Ok(mut url) = launch.lock() {
                                                *url = Some(start.authorization_url);
                                            }
                                        }
                                        Err(_) => {
                                            state.error = "Could not start Discord sign-in. Check this server's configuration.".into();
                                            state.busy = false;
                                        }
                                    }
                                });
                                next=Instant::now();
                            }
                            Command::SignOut=>{
                                pending=None;let mut warning=None;if let Some(c)=credential.take(){let revoked=c.authorize(http.post(format!("{}/api/auth/logout",c.server))).header("Origin",&c.server).send().await.is_ok_and(|response|response.status().is_success());let removed=remove(&c).is_ok();if !revoked||!removed{warning=Some("Discord sign-out could not be fully confirmed. Check server access and local credential storage.");}}
                                update(&shared,|s|{s.account=None;s.credential=None;s.busy=false;s.error.clear();});
                                if let Some(warning)=warning{set_error(&shared,warning);}
                            }
                            Command::Cancel=>{pending=None;update(&shared,|s|s.busy=false);}
                        }
                    }
                    if Instant::now()>=next{
                        if let Some((id,proof,deadline,generation))=&pending{
                            if Instant::now()>=*deadline{set_error(&shared,"Discord sign-in expired. Try again.");pending=None;update(&shared,|s|s.busy=false);}
                            else if let Ok(response)=http.post(format!("{server}/api/auth/discord/poll")).header("Origin",&server).json(&serde_json::json!({"requestId":id,"proof":proof})).send().await{
                                if response.status()==reqwest::StatusCode::OK{
                                    #[derive(Deserialize)]struct Issued{token:String,account:Account}
                                    if let Ok(bytes)=checked(response).await&&let Ok(issued)=serde_json::from_slice::<Issued>(&bytes)&&valid_token(&issued.token){
                                        let issued_credential = Credential { server: server.clone(), token: issued.token };
                                        let active = shared.lock().is_ok_and(|state| {
                                            state.attempt_generation == *generation && !stopped.load(Ordering::Acquire)
                                        });
                                        let saved = if active { Some(save(&issued_credential)) } else { None };
                                        let committed = active && shared.lock().is_ok_and(|mut state| {
                                            if state.attempt_generation != *generation || stopped.load(Ordering::Acquire) {
                                                return false;
                                            }
                                            if saved.as_ref().is_some_and(Result::is_err) {
                                                state.error = "Discord connected for this run, but the remembered login could not be saved locally.".into();
                                            }
                                            state.account = Some(issued.account);
                                            state.credential = Some(issued_credential.clone());
                                            state.busy = false;
                                            true
                                        });
                                        pending = None;
                                        if committed {
                                            credential = Some(issued_credential);
                                        } else {
                                            if saved.is_some_and(|result| result.is_ok()) {
                                                let _ = remove(&issued_credential);
                                            }
                                            let _ = issued_credential
                                                .authorize(http.post(format!("{server}/api/auth/logout")))
                                                .header("Origin", &server)
                                                .send()
                                                .await;
                                        }
                                    }
                                }else if response.status()==reqwest::StatusCode::UNAUTHORIZED{pending=None;set_error(&shared,"Discord sign-in was denied or expired. Try again.");update(&shared,|s|s.busy=false);}
                            }
                            next=Instant::now()+Duration::from_secs(2);
                        }else{
                            if Instant::now() >= next_config {
                                let available = async {
                                    let response = http.get(format!("{server}/api/auth/config")).send().await?;
                                    let bytes = checked(response).await?;
                                    let config: serde_json::Value = serde_json::from_slice(&bytes)?;
                                    config["discord"].as_bool().context("Missing Discord availability.")
                                }.await;
                                let interval = match available {
                                    Ok(available) => {
                                        update(&shared, |s| s.available = available);
                                        CONFIG_REFRESH_INTERVAL
                                    }
                                    Err(_) => SESSION_REFRESH_INTERVAL,
                                };
                                next_config = Instant::now() + interval;
                            }
                            if let Some(c)=&credential&&let Ok(response)=c.authorize(http.get(format!("{server}/api/auth/session"))).send().await{
                                if response.status()==reqwest::StatusCode::UNAUTHORIZED{let _=remove(c);credential=None;update(&shared,|s|{s.account=None;s.credential=None;});}
                                else if let Ok(bytes)=checked(response).await&&let Ok(account)=serde_json::from_slice::<Account>(&bytes){update(&shared,|s|{s.account=Some(account);s.credential=credential.clone();});}
                            }
                            next=Instant::now()+SESSION_REFRESH_INTERVAL;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            });
        }).expect("Discord login worker");
        Self {
            state,
            commands: Some(tx),
            browser,
            stop,
        }
    }
    #[cfg(test)]
    pub fn disabled() -> Self {
        Self::fixture(None)
    }
    #[cfg(any(test, feature = "ui-review"))]
    pub fn fixture(account: Option<Account>) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                account,
                ..State::default()
            })),
            commands: None,
            browser: Arc::default(),
            stop: Arc::new(AtomicBool::new(false)),
        }
    }
    pub fn state(&self) -> State {
        self.state.lock().map(|s| s.clone()).unwrap_or_default()
    }
    pub fn take_browser_url(&self) -> Option<String> {
        self.browser.lock().ok()?.take()
    }
    pub fn sign_in(&self, server: String) {
        if let (Some(tx), Ok(mut state)) = (&self.commands, self.state.lock()) {
            state.attempt_generation += 1;
            let _ = tx.send(Command::SignIn(server, state.attempt_generation));
        }
    }
    pub fn sign_out(&self) {
        if let Some(tx) = &self.commands {
            let _ = tx.send(Command::SignOut);
        }
    }
    pub fn cancel(&self) {
        update(&self.state, |state| {
            state.attempt_generation += 1;
            state.busy = false;
            if let Ok(mut url) = self.browser.lock() {
                *url = None;
            }
        });
        if let Some(tx) = &self.commands {
            let _ = tx.send(Command::Cancel);
        }
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}
fn update(state: &Mutex<State>, apply: impl FnOnce(&mut State)) {
    if let Ok(mut s) = state.lock() {
        apply(&mut s);
    }
}
fn set_error(state: &Mutex<State>, message: &str) {
    update(state, |s| s.error = message.into());
}
fn valid_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
#[cfg(windows)]
struct CredentialLock(std::fs::File);
#[cfg(windows)]
impl CredentialLock {
    fn acquire(server: &str) -> Result<Self> {
        let dir = crate::settings::app_dir()
            .map(|dir| dir.join("credentials"))
            .context("OS credential storage lock unavailable.")?;
        std::fs::create_dir_all(&dir)
            .map_err(|_| anyhow::anyhow!("Could not prepare OS credential lock."))?;
        let path = dir.join(format!(
            "discord-{:x}.lock",
            Sha256::digest(server.as_bytes())
        ));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|_| anyhow::anyhow!("Could not open OS credential lock."))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self(file)),
                Err(std::fs::TryLockError::WouldBlock) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        anyhow::bail!("Timed out waiting for OS credential storage.");
                    }
                    std::thread::sleep(remaining.min(Duration::from_millis(10)));
                }
                Err(std::fs::TryLockError::Error(_)) => {
                    anyhow::bail!("Could not lock OS credential storage.");
                }
            }
        }
    }
}
#[cfg(windows)]
impl Drop for CredentialLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
#[cfg(windows)]
fn entry(server: &str) -> Result<keyring::Entry> {
    ensure!(
        crate::admission::valid_server(server),
        "Invalid login server."
    );
    keyring::Entry::new("PodeTelar Discord v1", server)
        .map_err(|_| anyhow::anyhow!("OS credential storage unavailable."))
}
#[cfg(windows)]
fn load(server: &str) -> Result<Option<Credential>> {
    match entry(server)?.get_password() {
        Ok(token) => {
            ensure!(valid_token(&token), "Invalid remembered login.");
            Ok(Some(Credential {
                server: server.into(),
                token,
            }))
        }
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(_) => anyhow::bail!("Could not read remembered Discord login."),
    }
}
#[cfg(windows)]
fn save(credential: &Credential) -> Result<()> {
    ensure!(valid_token(&credential.token), "Invalid remembered login.");
    let entry = entry(&credential.server)?;
    let _lock = CredentialLock::acquire(&credential.server)?;
    entry
        .set_password(&credential.token)
        .map_err(|_| anyhow::anyhow!("Could not remember Discord login."))
}
#[cfg(windows)]
fn remove(credential: &Credential) -> Result<()> {
    ensure!(valid_token(&credential.token), "Invalid remembered login.");
    let entry = entry(&credential.server)?;
    let _lock = CredentialLock::acquire(&credential.server)?;
    match entry.get_password() {
        Ok(current) if current != credential.token => Ok(()),
        Ok(_) => match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => anyhow::bail!("Could not clear remembered Discord login."),
        },
        Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => anyhow::bail!("Could not clear remembered Discord login."),
    }
}

#[cfg(unix)]
mod unix_store {
    use super::{Credential, valid_token};
    use anyhow::{Context, Result, ensure};
    use serde::{Deserialize, Serialize};
    use sha2::{Digest, Sha256};
    use std::{
        ffi::CString,
        fs::{DirBuilder, File},
        io::{ErrorKind, Read, Write},
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
            unix::{ffi::OsStrExt, fs::DirBuilderExt},
        },
        path::{Path, PathBuf},
    };

    const MAX_CREDENTIALS_BYTES: u64 = 4096;

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StoredCredential {
        server: String,
        token: String,
    }

    fn credentials_dir() -> Result<PathBuf> {
        crate::settings::app_dir()
            .map(|dir| dir.join("credentials"))
            .context("Local credential storage unavailable.")
    }

    fn file_name(server: &str) -> Result<CString> {
        let name = format!("discord-{:x}.json", Sha256::digest(server.as_bytes()));
        CString::new(name).map_err(|_| anyhow::anyhow!("Invalid credential filename."))
    }

    fn path_cstring(path: &Path) -> Result<CString> {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| anyhow::anyhow!("Invalid local credential storage path."))
    }

    fn fstat_fd(fd: RawFd) -> Result<libc::stat> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        let rc = unsafe { libc::fstat(fd, stat.as_mut_ptr()) };
        ensure!(rc == 0, "Could not inspect local credential storage.");
        Ok(unsafe { stat.assume_init() })
    }

    fn lock_dir(fd: RawFd) -> Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(());
            }
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EWOULDBLOCK) => {
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        anyhow::bail!("Timed out waiting for local credential storage.");
                    }
                    std::thread::sleep(remaining.min(std::time::Duration::from_millis(10)));
                }
                _ => anyhow::bail!("Could not lock local credential storage."),
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn has_acl(fd: RawFd) -> Result<bool> {
        const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;
        const ACL_FIRST_ENTRY: libc::c_int = 0;
        unsafe extern "C" {
            fn acl_get_fd_np(fd: libc::c_int, acl_type: libc::c_int) -> *mut libc::c_void;
            fn acl_get_entry(
                acl: *mut libc::c_void,
                entry_id: libc::c_int,
                entry_p: *mut *mut libc::c_void,
            ) -> libc::c_int;
            fn acl_free(obj_p: *mut libc::c_void) -> libc::c_int;
        }
        struct Acl(*mut libc::c_void);
        impl Drop for Acl {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        let _ = acl_free(self.0);
                    }
                }
            }
        }
        let acl = unsafe { acl_get_fd_np(fd, ACL_TYPE_EXTENDED) };
        if acl.is_null() {
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ENOENT | libc::ENOTSUP | libc::EOPNOTSUPP) => Ok(false),
                _ => anyhow::bail!("Could not inspect local credential ACL."),
            };
        }
        let _guard = Acl(acl);
        let mut entry: *mut libc::c_void = std::ptr::null_mut();
        Ok(unsafe { acl_get_entry(acl, ACL_FIRST_ENTRY, &mut entry) } == 0)
    }

    #[cfg(not(target_os = "macos"))]
    fn has_acl(_fd: RawFd) -> Result<bool> {
        Ok(false)
    }

    #[cfg(target_os = "macos")]
    fn clear_acl(fd: RawFd) -> Result<()> {
        if !has_acl(fd)? {
            return Ok(());
        }
        const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;
        unsafe extern "C" {
            fn acl_init(count: libc::c_int) -> *mut libc::c_void;
            fn acl_set_fd_np(
                fd: libc::c_int,
                acl: *mut libc::c_void,
                acl_type: libc::c_int,
            ) -> libc::c_int;
            fn acl_free(obj_p: *mut libc::c_void) -> libc::c_int;
        }
        struct Acl(*mut libc::c_void);
        impl Drop for Acl {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        let _ = acl_free(self.0);
                    }
                }
            }
        }
        let empty = unsafe { acl_init(0) };
        ensure!(!empty.is_null(), "Could not clear local credential ACL.");
        let _guard = Acl(empty);
        ensure!(
            unsafe { acl_set_fd_np(fd, empty, ACL_TYPE_EXTENDED) } == 0,
            "Could not clear local credential ACL."
        );
        ensure!(!has_acl(fd)?, "Local credential ACL remained active.");
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    fn clear_acl(_fd: RawFd) -> Result<()> {
        Ok(())
    }

    fn open_dir_nofollow(dir: &Path) -> Result<Option<OwnedFd>> {
        let c_dir = path_cstring(dir)?;
        let raw = unsafe {
            libc::open(
                c_dir.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::NotFound {
                return Ok(None);
            }
            anyhow::bail!("Could not access local credential storage.");
        }
        Ok(Some(unsafe { OwnedFd::from_raw_fd(raw) }))
    }

    fn verify_owner_only(fd: RawFd, expected_type: libc::mode_t) -> Result<libc::stat> {
        let stat = fstat_fd(fd)?;
        let euid = unsafe { libc::geteuid() };
        ensure!(
            (stat.st_mode & libc::S_IFMT) == expected_type,
            "Local credential storage entry has unexpected type."
        );
        ensure!(
            stat.st_uid == euid,
            "Local credential storage is not owned by the current user."
        );
        ensure!(
            (stat.st_mode & 0o077) == 0,
            "Local credential storage permissions are too broad."
        );
        ensure!(
            !has_acl(fd)?,
            "Local credential storage has unexpected ACL permissions."
        );
        Ok(stat)
    }

    fn open_private_dir_for_read(dir: &Path) -> Result<Option<OwnedFd>> {
        let Some(dir_fd) = open_dir_nofollow(dir)? else {
            return Ok(None);
        };
        verify_owner_only(dir_fd.as_raw_fd(), libc::S_IFDIR)?;
        Ok(Some(dir_fd))
    }

    fn open_or_create_private_dir(dir: &Path) -> Result<OwnedFd> {
        let dir_fd = match open_dir_nofollow(dir)? {
            Some(fd) => fd,
            None => {
                if let Some(parent) = dir.parent() {
                    std::fs::create_dir_all(parent).map_err(|_| {
                        anyhow::anyhow!("Could not create local credential storage.")
                    })?;
                }
                match DirBuilder::new().mode(0o700).create(dir) {
                    Ok(()) => {}
                    Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                    Err(_) => anyhow::bail!("Could not create local credential storage."),
                }
                open_dir_nofollow(dir)?.context("Could not access local credential storage.")?
            }
        };
        let stat = fstat_fd(dir_fd.as_raw_fd())?;
        let euid = unsafe { libc::geteuid() };
        ensure!(
            (stat.st_mode & libc::S_IFMT) == libc::S_IFDIR && stat.st_uid == euid,
            "Local credential storage directory is invalid."
        );
        ensure!(
            unsafe { libc::fchmod(dir_fd.as_raw_fd(), 0o700) } == 0,
            "Could not secure local credential storage."
        );
        clear_acl(dir_fd.as_raw_fd())?;
        verify_owner_only(dir_fd.as_raw_fd(), libc::S_IFDIR)?;
        Ok(dir_fd)
    }

    struct TempCleanup<'a> {
        dir_fd: RawFd,
        name: &'a CString,
        armed: bool,
    }
    impl Drop for TempCleanup<'_> {
        fn drop(&mut self) {
            if self.armed {
                unsafe {
                    let _ = libc::unlinkat(self.dir_fd, self.name.as_ptr(), 0);
                }
            }
        }
    }

    fn read_from_dir(dir_fd: RawFd, server: &str) -> Result<Option<Credential>> {
        let name = file_name(server)?;
        let raw = unsafe {
            libc::openat(
                dir_fd,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if raw < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::NotFound {
                return Ok(None);
            }
            anyhow::bail!("Could not read remembered Discord login.");
        }
        let file_fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let stat = verify_owner_only(file_fd.as_raw_fd(), libc::S_IFREG)?;
        ensure!(
            stat.st_size >= 0 && (stat.st_size as u64) <= MAX_CREDENTIALS_BYTES,
            "Remembered Discord login file is too large."
        );
        let mut bytes = Vec::new();
        File::from(file_fd)
            .take(MAX_CREDENTIALS_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| anyhow::anyhow!("Could not read remembered Discord login."))?;
        ensure!(
            bytes.len() <= MAX_CREDENTIALS_BYTES as usize,
            "Remembered Discord login file is too large."
        );
        let stored: StoredCredential = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid remembered Discord login file."))?;
        ensure!(
            stored.server == server && valid_token(&stored.token),
            "Invalid remembered login."
        );
        Ok(Some(Credential {
            server: stored.server,
            token: stored.token,
        }))
    }

    pub(super) fn load_in(dir: &Path, server: &str) -> Result<Option<Credential>> {
        ensure!(
            crate::admission::valid_server(server),
            "Invalid login server."
        );
        let Some(dir_fd) = open_private_dir_for_read(dir)? else {
            return Ok(None);
        };
        read_from_dir(dir_fd.as_raw_fd(), server)
    }

    pub(super) fn save_in(dir: &Path, credential: &Credential) -> Result<()> {
        ensure!(
            crate::admission::valid_server(&credential.server),
            "Invalid login server."
        );
        ensure!(valid_token(&credential.token), "Invalid remembered login.");
        let bytes = serde_json::to_vec(&StoredCredential {
            server: credential.server.clone(),
            token: credential.token.clone(),
        })
        .map_err(|_| anyhow::anyhow!("Could not encode remembered Discord login."))?;
        ensure!(
            bytes.len() <= MAX_CREDENTIALS_BYTES as usize,
            "Remembered Discord login file is too large."
        );
        let dir_fd = open_or_create_private_dir(dir)?;
        lock_dir(dir_fd.as_raw_fd())?;
        let final_name = file_name(&credential.server)?;

        let mut tmp_name = None;
        let mut tmp_fd = None;
        for _ in 0..16 {
            let candidate =
                CString::new(format!(".discord-login-{:016x}.tmp", rand::random::<u64>()))
                    .map_err(|_| anyhow::anyhow!("Invalid temporary credential filename."))?;
            let raw = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    candidate.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if raw >= 0 {
                tmp_name = Some(candidate);
                tmp_fd = Some(unsafe { OwnedFd::from_raw_fd(raw) });
                break;
            }
            if std::io::Error::last_os_error().kind() != ErrorKind::AlreadyExists {
                anyhow::bail!("Could not remember Discord login.");
            }
        }
        let tmp_name = tmp_name.context("Could not allocate temporary credential file.")?;
        let tmp_fd = tmp_fd.context("Could not allocate temporary credential file.")?;
        let mut cleanup = TempCleanup {
            dir_fd: dir_fd.as_raw_fd(),
            name: &tmp_name,
            armed: true,
        };

        ensure!(
            unsafe { libc::fchmod(tmp_fd.as_raw_fd(), 0o600) } == 0,
            "Could not secure remembered Discord login."
        );
        clear_acl(tmp_fd.as_raw_fd())?;
        verify_owner_only(tmp_fd.as_raw_fd(), libc::S_IFREG)?;

        let mut file = File::from(tmp_fd);
        file.write_all(&bytes)
            .and_then(|()| file.flush())
            .and_then(|()| file.sync_all())
            .map_err(|_| anyhow::anyhow!("Could not remember Discord login."))?;
        drop(file);

        let rc = unsafe {
            libc::renameat(
                dir_fd.as_raw_fd(),
                tmp_name.as_ptr(),
                dir_fd.as_raw_fd(),
                final_name.as_ptr(),
            )
        };
        ensure!(rc == 0, "Could not remember Discord login.");
        cleanup.armed = false;
        Ok(())
    }

    pub(super) fn remove_in(dir: &Path, credential: &Credential) -> Result<()> {
        ensure!(
            crate::admission::valid_server(&credential.server),
            "Invalid login server."
        );
        ensure!(valid_token(&credential.token), "Invalid remembered login.");
        let Some(dir_fd) = open_dir_nofollow(dir)? else {
            return Ok(());
        };
        let stat = fstat_fd(dir_fd.as_raw_fd())?;
        let euid = unsafe { libc::geteuid() };
        ensure!(
            (stat.st_mode & libc::S_IFMT) == libc::S_IFDIR && stat.st_uid == euid,
            "Local credential storage directory is invalid."
        );
        lock_dir(dir_fd.as_raw_fd())?;
        let Some(current) = read_from_dir(dir_fd.as_raw_fd(), &credential.server)? else {
            return Ok(());
        };
        if current.token != credential.token {
            return Ok(());
        }
        let name = file_name(&credential.server)?;
        let rc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name.as_ptr(), 0) };
        if rc != 0 && std::io::Error::last_os_error().kind() != ErrorKind::NotFound {
            anyhow::bail!("Could not clear remembered Discord login.");
        }
        Ok(())
    }

    pub(super) fn load(server: &str) -> Result<Option<Credential>> {
        load_in(&credentials_dir()?, server)
    }

    pub(super) fn save(credential: &Credential) -> Result<()> {
        save_in(&credentials_dir()?, credential)
    }

    pub(super) fn remove(credential: &Credential) -> Result<()> {
        remove_in(&credentials_dir()?, credential)
    }

    #[cfg(test)]
    pub(super) fn stored_path(dir: &Path, server: &str) -> PathBuf {
        dir.join(format!(
            "discord-{:x}.json",
            Sha256::digest(server.as_bytes())
        ))
    }
}

#[cfg(unix)]
use unix_store::{load, remove, save};

#[cfg(not(any(windows, unix)))]
fn load(_server: &str) -> Result<Option<Credential>> {
    anyhow::bail!("Local credential storage unavailable.")
}
#[cfg(not(any(windows, unix)))]
fn save(_credential: &Credential) -> Result<()> {
    anyhow::bail!("Local credential storage unavailable.")
}
#[cfg(not(any(windows, unix)))]
fn remove(_credential: &Credential) -> Result<()> {
    anyhow::bail!("Local credential storage unavailable.")
}
async fn checked(mut response: reqwest::Response) -> Result<Vec<u8>> {
    ensure!(response.status().is_success(), "Account request denied.");
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("Account response unavailable.")?
    {
        ensure!(
            bytes.len() + chunk.len() <= 65536,
            "Account response too large."
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credentials_are_only_selected_for_their_exact_backend() {
        let c = Credential {
            server: "https://one.example".into(),
            token: "a".repeat(43),
        };
        assert!(c.for_server("https://one.example").is_some());
        assert!(c.for_server("https://two.example").is_none());
        assert!(valid_token(&"a".repeat(43)));
        assert!(!valid_token("bad"));
    }
    #[cfg(windows)]
    #[test]
    fn windows_credential_store_round_trip_is_scoped_and_removable() {
        let server = format!("https://credential-test-{}.invalid", rand::random::<u64>());
        let credential = Credential {
            server: server.clone(),
            token: base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(rand::random::<[u8; 32]>()),
        };
        let result = (|| -> Result<()> {
            save(&credential)?;
            let restored = load(&server)?.context("Test credential unavailable")?;
            ensure!(
                restored.for_server(&server) == credential.for_server(&server),
                "Credential changed"
            );
            Ok(())
        })();
        let removed = remove(&credential);
        assert!(result.is_ok());
        assert!(removed.is_ok());
        assert!(load(&server).unwrap().is_none());
    }
    #[cfg(unix)]
    #[test]
    fn unix_private_file_store_is_scoped_restricted_and_removable() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("credentials");
        let server_one = "https://one.example";
        let server_two = "https://two.example";
        let cred_one = Credential {
            server: server_one.into(),
            token: base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(rand::random::<[u8; 32]>()),
        };
        let cred_two = Credential {
            server: server_two.into(),
            token: base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(rand::random::<[u8; 32]>()),
        };

        assert!(unix_store::load_in(&dir, server_one).unwrap().is_none());
        unix_store::save_in(&dir, &cred_one).unwrap();
        unix_store::save_in(&dir, &cred_two).unwrap();

        let dir_mode = std::fs::symlink_metadata(&dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_one = unix_store::stored_path(&dir, server_one);
        let file_two = unix_store::stored_path(&dir, server_two);
        assert_ne!(file_one, file_two);
        let file_mode = std::fs::symlink_metadata(&file_one)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);

        let restored_one = unix_store::load_in(&dir, server_one).unwrap().unwrap();
        let restored_two = unix_store::load_in(&dir, server_two).unwrap().unwrap();
        assert_eq!(
            restored_one.for_server(server_one),
            cred_one.for_server(server_one)
        );
        assert_eq!(
            restored_two.for_server(server_two),
            cred_two.for_server(server_two)
        );
        assert!(
            unix_store::load_in(&dir, "https://other.example")
                .unwrap()
                .is_none()
        );

        // A corrupt entry for one server never affects saving or reading another server.
        std::fs::write(&file_one, b"{not json").unwrap();
        assert!(unix_store::load_in(&dir, server_one).is_err());
        let cred_three = Credential {
            server: "https://three.example".into(),
            token: "c".repeat(43),
        };
        unix_store::save_in(&dir, &cred_three).unwrap();
        assert_eq!(
            unix_store::load_in(&dir, server_two)
                .unwrap()
                .unwrap()
                .for_server(server_two),
            cred_two.for_server(server_two)
        );
        assert_eq!(
            unix_store::load_in(&dir, "https://three.example")
                .unwrap()
                .unwrap()
                .for_server("https://three.example"),
            cred_three.for_server("https://three.example")
        );

        // A stale credential removal must not delete a newer token saved for the same server.
        let newer_two = Credential {
            server: server_two.into(),
            token: "d".repeat(43),
        };
        unix_store::save_in(&dir, &newer_two).unwrap();
        unix_store::remove_in(&dir, &cred_two).unwrap();
        assert_eq!(
            unix_store::load_in(&dir, server_two)
                .unwrap()
                .unwrap()
                .for_server(server_two),
            newer_two.for_server(server_two)
        );

        // Removing a corrupt file fails closed rather than silently deleting it.
        assert!(unix_store::remove_in(&dir, &cred_one).is_err());
        unix_store::save_in(&dir, &cred_one).unwrap();
        unix_store::remove_in(&dir, &cred_one).unwrap();
        assert!(!file_one.exists());
        assert!(unix_store::load_in(&dir, server_one).unwrap().is_none());
        unix_store::remove_in(&dir, &newer_two).unwrap();
        assert!(!file_two.exists());
    }
    #[cfg(unix)]
    #[test]
    fn unix_private_file_store_rejects_broad_permissions_and_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("credentials");
        let server = "https://one.example";
        let credential = Credential {
            server: server.into(),
            token: "a".repeat(43),
        };
        unix_store::save_in(&dir, &credential).unwrap();
        let file = unix_store::stored_path(&dir, server);

        // Broad file permissions are rejected on read.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(unix_store::load_in(&dir, server).is_err());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Broad directory permissions are rejected on read.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(unix_store::load_in(&dir, server).is_err());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let target = root.path().join("outside.json");
        std::fs::write(&target, b"untouched").unwrap();
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&target, &file).unwrap();
        assert!(unix_store::load_in(&dir, server).is_err());

        // Saving atomically replaces the symlink without modifying its target.
        unix_store::save_in(&dir, &credential).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
        assert!(
            std::fs::symlink_metadata(&file)
                .unwrap()
                .file_type()
                .is_file()
        );
        assert_eq!(
            unix_store::load_in(&dir, server)
                .unwrap()
                .unwrap()
                .for_server(server),
            Some(credential.token.as_str())
        );

        // A FIFO at the credential path must fail fast without blocking.
        std::fs::remove_file(&file).unwrap();
        let fifo = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(unix_store::load_in(&dir, server).is_err());

        // A symlinked credentials directory is rejected on read, write, and remove.
        let link_dir = root.path().join("link-credentials");
        std::os::unix::fs::symlink(&dir, &link_dir).unwrap();
        assert!(unix_store::load_in(&link_dir, server).is_err());
        assert!(unix_store::save_in(&link_dir, &credential).is_err());
        assert!(unix_store::remove_in(&link_dir, &credential).is_err());
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_private_file_store_rejects_and_strips_acls() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("credentials");
        let server = "https://acl.example";
        let credential = Credential {
            server: server.into(),
            token: "b".repeat(43),
        };
        unix_store::save_in(&dir, &credential).unwrap();
        let file = unix_store::stored_path(&dir, server);

        // Adding an ACL to the file causes load to fail even with 0600 mode bits.
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow read"])
            .arg(&file)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(unix_store::load_in(&dir, server).is_err());

        // Adding an ACL to the directory causes load to fail even with 0700 mode bits.
        let status = std::process::Command::new("/bin/chmod")
            .args(["-N"])
            .arg(&file)
            .status()
            .unwrap();
        assert!(status.success());
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow list,file_inherit,directory_inherit"])
            .arg(&dir)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(unix_store::load_in(&dir, server).is_err());

        // Saving strips ACLs on both the directory and the newly written file.
        unix_store::save_in(&dir, &credential).unwrap();
        assert_eq!(
            unix_store::load_in(&dir, server)
                .unwrap()
                .unwrap()
                .for_server(server),
            Some(credential.token.as_str())
        );
    }
}
