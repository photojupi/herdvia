use crate::{autostart_logic, ipc, log};
use std::{
    env,
    fs::{self, OpenOptions},
    io,
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA,
            ERROR_PIPE_BUSY, FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
        System::{
            Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle},
            Pipes::{GetNamedPipeServerProcessId, PeekNamedPipe},
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
                REG_SAM_FLAGS, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW,
                RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
            },
            RestartManager::{
                CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RM_UNIQUE_PROCESS, RmEndSession, RmGetList,
                RmRegisterResources, RmStartSession,
            },
            SystemInformation::GetSystemDirectoryW,
            Threading::{
                ABOVE_NORMAL_PRIORITY_CLASS, CREATE_BREAKAWAY_FROM_JOB, CreateProcessW,
                DETACHED_PROCESS, GetCurrentProcess, GetProcessTimes, OpenProcess,
                OpenProcessToken, PROCESS_INFORMATION, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
                QueryFullProcessImageNameW, STARTUPINFOW, SetPriorityClass, TerminateProcess,
                WaitForSingleObject,
            },
        },
    },
    core::w,
};

const RUN_KEY: *const u16 = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE: *const u16 = w!("herdvia");
const WAIT: Duration = Duration::from_secs(5);

pub async fn install() -> io::Result<()> {
    reject_elevated_install()?;
    autostart_logic::validate_install(env::var_os("HERDVIA_DIR").is_some())?;
    let executable = env::current_exe()?;
    let command =
        autostart_logic::run_command(&executable.as_os_str().encode_wide().collect::<Vec<_>>())?;
    let log = log_path()?;
    let registered = registered()?;
    let startup = Startup::new()?;
    // Between two runs of the agent there is only the supervisor.
    let supervised = startup.supervised()?;
    let mut agent = startup.agent().await;
    if !registered {
        agent = Ok(agent?);
    }
    let running = supervised || !matches!(agent, Ok(None));
    let stop = autostart_logic::install_requires_stop(registered, running)?;
    if autostart_logic::unstable_path(
        &executable.to_string_lossy(),
        &env::temp_dir().to_string_lossy(),
    ) {
        eprintln!(
            "herdvia: warning: executable is in a temporary or target directory: {}",
            executable.display()
        );
    }
    if stop {
        startup.stop(agent).await?;
    }
    register(&command)?;
    let started = async {
        start_detached(command)?;
        wait_for_pipe(&startup.pipe, true).await
    }
    .await;
    started.map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "{err}; Run registration remains; check {} and run herdvia agent install again",
                log.display()
            ),
        )
    })
}

pub async fn uninstall() -> io::Result<()> {
    unregister()?;
    let startup = Startup::new()?;
    let agent = startup.agent().await;
    startup.stop(agent).await
}

/// What `agent --log`, the registered command, runs: starts the agent as a child process and
/// starts it again whenever it ends other than on purpose, as launchd does on macOS.
pub fn supervise() -> io::Result<()> {
    redirect_log()?;
    ipc::reject_elevated()?;
    let dir = ipc::data_dir()?;
    ipc::prepare_dir(&dir)?;
    let _lock = ipc::hold_lock(&dir, ipc::SUPERVISOR_LOCK)?;
    autostart_logic::supervise(
        || {
            let started = Instant::now();
            // The path stays the same when an upgrade renames the running executable, so the
            // next start runs the new one.
            let ended = env::current_exe().and_then(|exe| {
                let mut agent = Command::new(exe)
                    .args(["agent", "--supervised"])
                    .stdin(Stdio::piped())
                    .spawn()?;
                // Kept open while the agent runs, for check_supervisor. `wait` would close it.
                let _stdin = agent.stdin.take();
                agent.wait()
            });
            (ended, started.elapsed())
        },
        |text, delay| {
            log::line(log::Kind::Other, text);
            thread::sleep(delay);
        },
    );
    Ok(())
}

/// What the supervisor starts: the agent, with its output appended to the log.
pub async fn run_supervised() -> io::Result<()> {
    let log = redirect_log()?;
    // Open for as long as this process runs, so that Startup::stop finds it with the supervisor
    // even before it has a pipe.
    let _supervisor = ipc::open_lock(&ipc::data_dir()?, ipc::SUPERVISOR_LOCK)?;
    check_supervisor(io::stdin().as_raw_handle())?;
    crate::agent::run(Some(log)).await
}

/// Fails when `stdin`, the pipe from this agent's own supervisor, is closed: Startup::stop ended
/// that supervisor, and may have looked for its agent before this process had the lock file
/// open. Called with the file open, so that one of the two sees the other. The lock would not
/// do: a new supervisor may hold it already.
fn check_supervisor(stdin: HANDLE) -> io::Result<()> {
    // SAFETY: stdin stays open for the call, and all outputs are optional.
    if unsafe { PeekNamedPipe(stdin, null_mut(), 0, null_mut(), null_mut(), null_mut()) } == 0 {
        let err = io::Error::last_os_error();
        return Err(io::Error::new(
            err.kind(),
            format!("the supervisor of this agent has ended: {err}"),
        ));
    }
    Ok(())
}

fn reject_elevated_install() -> io::Result<()> {
    if elevated()? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "run herdvia agent install from a normal PowerShell window without administrator privileges",
        ));
    }
    Ok(())
}

/// Whether this process runs with an elevated administrator token.
pub(crate) fn elevated() -> io::Result<bool> {
    let mut token = null_mut();
    // SAFETY: token is writable; only TOKEN_QUERY access is requested for the
    // current process's token, and GetCurrentProcess returns a pseudo-handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful OpenProcessToken transferred one owned handle to us.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0;
    // SAFETY: token is live; elevation is an aligned, writable TOKEN_ELEVATION
    // buffer of the supplied size, and returned is a writable output pointer.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of_val(&elevation) as u32,
            &mut returned,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(elevation.TokenIsElevated != 0)
}

/// Moves this process above the normal priority that builds and other work run at, so that a busy
/// PC does not delay keystrokes. Child processes do not inherit it.
pub(crate) fn raise_priority() -> io::Result<()> {
    // SAFETY: GetCurrentProcess returns a pseudo-handle that is always valid for this process.
    if unsafe { SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn log_path() -> io::Result<PathBuf> {
    env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(|dir| PathBuf::from(dir).join("herdvia/herdvia.log"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA is not set"))
}

pub fn redirect_log() -> io::Result<PathBuf> {
    let path = log_path()?;
    fs::create_dir_all(path.parent().unwrap())?;
    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    // SAFETY: file owns a writable append handle. On success it is retained
    // for the process lifetime below, including the final error diagnostic.
    if unsafe { SetStdHandle(STD_OUTPUT_HANDLE, file.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let handle = file.into_raw_handle();
    // SAFETY: handle remains open until process exit; SetStdHandle does not
    // duplicate or close it. Rust stdout/stderr use these Win32 standard handles.
    if unsafe { SetStdHandle(STD_ERROR_HANDLE, handle) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(path)
}

fn win32_result(result: u32) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(result as i32))
    }
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: this wrapper uniquely owns a successfully opened registry key.
        unsafe { RegCloseKey(self.0) };
    }
}

fn open_run(access: REG_SAM_FLAGS) -> io::Result<Option<Key>> {
    let mut key = null_mut();
    // SAFETY: RUN_KEY is NUL-terminated and key is a writable output pointer.
    let result = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, access, &mut key) };
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    win32_result(result)?;
    Ok(Some(Key(key)))
}

fn registered() -> io::Result<bool> {
    let Some(key) = open_run(KEY_QUERY_VALUE)? else {
        return Ok(false);
    };
    let mut size = 0;
    // SAFETY: key is live, VALUE is NUL-terminated, and a null data buffer
    // requests only the size. Any existing value counts as a registration.
    let result =
        unsafe { RegQueryValueExW(key.0, VALUE, null(), null_mut(), null_mut(), &mut size) };
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    win32_result(result)?;
    Ok(true)
}

/// The Run value's command, or None when none is registered. Only reads the registry.
pub(crate) fn registered_command() -> io::Result<Option<Vec<u16>>> {
    let Some(key) = open_run(KEY_QUERY_VALUE)? else {
        return Ok(None);
    };
    let mut kind = 0;
    let mut size = 0;
    // SAFETY: key is live, VALUE is NUL-terminated, and a null data buffer
    // requests only the value's type and size in bytes.
    let result =
        unsafe { RegQueryValueExW(key.0, VALUE, null(), &mut kind, null_mut(), &mut size) };
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    win32_result(result)?;
    if kind != REG_SZ {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the Run value is not a string",
        ));
    }
    let mut data = vec![0_u16; (size as usize).div_ceil(size_of::<u16>())];
    let mut size = size_of_val(data.as_slice()) as u32;
    // SAFETY: data is writable, u16-aligned, and size holds its length in bytes.
    win32_result(unsafe {
        RegQueryValueExW(
            key.0,
            VALUE,
            null(),
            null_mut(),
            data.as_mut_ptr().cast(),
            &mut size,
        )
    })?;
    data.truncate(size as usize / size_of::<u16>());
    Ok(Some(data))
}

fn register(command: &[u16]) -> io::Result<()> {
    let mut key = null_mut();
    // SAFETY: all strings are NUL-terminated, key is writable, and the default
    // security descriptor is used for the current user's nonvolatile key.
    win32_result(unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            0,
            null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            null(),
            &mut key,
            null_mut(),
        )
    })?;
    let key = Key(key);
    // SAFETY: command is the NUL-terminated UTF-16 REG_SZ generated above;
    // its byte length includes the terminator and fits u32 (259 units plus NUL).
    win32_result(unsafe {
        RegSetValueExW(
            key.0,
            VALUE,
            0,
            REG_SZ,
            command.as_ptr().cast(),
            size_of_val(command) as u32,
        )
    })
}

fn unregister() -> io::Result<()> {
    let Some(key) = open_run(KEY_SET_VALUE)? else {
        return Ok(());
    };
    // SAFETY: key is live and VALUE is NUL-terminated. Only this value is removed.
    let result = unsafe { RegDeleteValueW(key.0, VALUE) };
    if result == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        win32_result(result)
    }
}

/// Where automatic startup's supervisor and agent are found: always at the default pipe and
/// data folder, even with HERDVIA_DIR set.
struct Startup {
    pipe: String,
    dir: PathBuf,
}

impl Startup {
    fn new() -> io::Result<Self> {
        Ok(Self {
            pipe: ipc::default_pipe()?,
            dir: ipc::default_dir()?,
        })
    }

    /// Whether a supervisor is running, which holds its lock file locked.
    fn supervised(&self) -> io::Result<bool> {
        if !self.dir.join(ipc::SUPERVISOR_LOCK).try_exists()? {
            return Ok(false);
        }
        match ipc::hold_lock(&self.dir, ipc::SUPERVISOR_LOCK) {
            Ok(_) => Ok(false),
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => Ok(true),
            Err(err) => Err(err),
        }
    }

    /// The herdvia processes that have this lock file open.
    fn holders(&self, lock: &str) -> io::Result<Vec<OwnedHandle>> {
        let path = self.dir.join(lock);
        if !path.try_exists()? {
            return Ok(Vec::new());
        }
        // One that cannot be opened or checked is never ended, so it counts as another program.
        Ok(file_users(&path)?
            .iter()
            .filter_map(|found| herdvia_process(found).ok().flatten())
            .collect())
    }

    /// The running agent's process, or None without an agent. Empty when it has just ended.
    async fn agent(&self) -> io::Result<Option<Vec<OwnedHandle>>> {
        match agent_pipe(&self.pipe).await {
            Ok(Some(pipe)) => Ok(Some(pipe_server(&pipe)?.into_iter().collect())),
            Ok(None) => Ok(None),
            // A stuck agent makes no new pipe instance after a client took the last one.
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                let holders = self.holders(ipc::AGENT_LOCK)?;
                if holders.is_empty() {
                    return Err(io::Error::other(
                        "the agent does not answer, and its process could not be identified; end every herdvia.exe in Task Manager and run this command again",
                    ));
                }
                Ok(Some(holders))
            }
            Err(err) => Err(err),
        }
    }

    /// Ends the supervisor and the agent that it started, which has the file open too and may come
    /// first: that one ends with 0, which ends the supervisor. Until none is left, for an agent
    /// started since the last lookup.
    fn end_supervisor(&self) -> io::Result<()> {
        loop {
            let holders = self.holders(ipc::SUPERVISOR_LOCK)?;
            if holders.is_empty() {
                return Ok(());
            }
            // Tries every one before it returns an error.
            let ended: Vec<_> = holders.iter().map(end_process).collect();
            ended.into_iter().collect::<io::Result<()>>()?;
        }
    }

    /// Ends the supervisor and the agent that `agent` found, and waits until the pipe is gone and
    /// the supervisor's lock is free.
    async fn stop(&self, agent: io::Result<Option<Vec<OwnedHandle>>>) -> io::Result<()> {
        // The supervisor first, which would start the agent again. An error counts only if the
        // supervisor is still there at the end: one that was not found ends with its agent.
        let supervisor = self.end_supervisor();
        let agent = match agent {
            Ok(agent) => agent,
            // The agent may have ended during that lookup, or just now with its supervisor. Not
            // after a lookup that succeeded: the pipe of an agent that just ended may look busy.
            Err(_) => self.agent().await?,
        };
        for process in agent.iter().flatten() {
            end_process(process)?;
        }
        wait_for_pipe(&self.pipe, false).await?;
        // Windows may release the lock of a process some time after it has ended.
        let deadline = Instant::now() + WAIT;
        loop {
            let supervised = self.supervised();
            if matches!(supervised, Ok(false)) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                supervisor?;
                supervised?;
                return Err(io::Error::other(
                    "the supervisor of the agent could not be identified; end every herdvia.exe in Task Manager and run this command again",
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

async fn agent_pipe(name: &str) -> io::Result<Option<ipc::ClientStream>> {
    match ipc::connect_named(name).await {
        Ok(pipe) => Ok(Some(pipe)), // connect_named has verified the owner SID.
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

async fn wait_for_pipe(name: &str, present: bool) -> io::Result<()> {
    tokio::time::timeout(WAIT, async {
        loop {
            match agent_pipe(name).await {
                Ok(pipe) if pipe.is_some() == present => return Ok(()),
                Ok(_) => {}
                Err(err) if !present && err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {}
                Err(err) => return Err(err),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            if present {
                "agent pipe did not appear within 5 seconds"
            } else {
                "agent pipe did not disappear within 5 seconds"
            },
        )
    })?
}

/// The process that serves a pipe whose owner SID was checked, or None when it has just ended.
fn pipe_server(pipe: &ipc::ClientStream) -> io::Result<Option<OwnedHandle>> {
    let mut pid = 0;
    // SAFETY: pipe is a live client whose owner SID was checked by ipc::connect_named;
    // pid is writable. Holding the pipe does not prevent server PID reuse.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pid came from the verified local pipe. Request only termination
    // and synchronization rights, and do not allow handle inheritance.
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        let err = io::Error::last_os_error();
        // The server may have exited between the pipe lookup and OpenProcess.
        if err.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(None);
        }
        return Err(err);
    }
    // SAFETY: successful OpenProcess transferred one owned handle to us.
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut current_pid = 0;
    // SAFETY: pipe remains live and current_pid is writable. Recheck after
    // OpenProcess because the PID may have been reused before it opened.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut current_pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if current_pid != pid {
        return Err(io::Error::other(
            "agent pipe server PID changed; refusing to terminate",
        ));
    }
    Ok(Some(process))
}

/// Ends a Restart Manager session.
struct RestartSession(u32);

impl Drop for RestartSession {
    fn drop(&mut self) {
        // SAFETY: this wrapper uniquely owns a successfully started session.
        unsafe { RmEndSession(self.0) };
    }
}

/// The processes that have the file open, as PIDs with start times, from the Restart Manager.
fn file_users(path: &Path) -> io::Result<Vec<RM_UNIQUE_PROCESS>> {
    let mut session = 0;
    let mut key = [0_u16; CCH_RM_SESSION_KEY as usize + 1];
    // SAFETY: session is writable, and key has room for a session key and its NUL.
    win32_result(unsafe { RmStartSession(&mut session, 0, key.as_mut_ptr()) })?;
    let session = RestartSession(session);
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: the session is live, the one file name is NUL-terminated and lives for the
    // call, and the counts of the two null arrays are 0.
    win32_result(unsafe {
        RmRegisterResources(session.0, 1, &path.as_ptr(), 0, null(), 0, null())
    })?;
    let mut infos = vec![RM_PROCESS_INFO::default(); 4];
    loop {
        let mut needed = 0;
        let mut count = infos.len() as u32;
        let mut reasons = 0;
        // SAFETY: the session is live, infos has room for count entries, and the other
        // pointers are writable outputs.
        let result = unsafe {
            RmGetList(
                session.0,
                &mut needed,
                &mut count,
                infos.as_mut_ptr(),
                &mut reasons,
            )
        };
        if result == ERROR_MORE_DATA {
            infos.resize(needed as usize, RM_PROCESS_INFO::default());
            continue;
        }
        win32_result(result)?;
        infos.truncate(count as usize);
        return Ok(infos.iter().map(|info| info.Process).collect());
    }
}

/// Opens a process that has a lock file open, for ending it. None unless it still is the process
/// that the Restart Manager found, runs as this user and is a herdvia other than this one: an
/// antivirus or backup program may have the file open too.
fn herdvia_process(found: &RM_UNIQUE_PROCESS) -> io::Result<Option<OwnedHandle>> {
    if found.dwProcessId == std::process::id() {
        return Ok(None);
    }
    // SAFETY: requests only the rights used below, without handle inheritance.
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
            0,
            found.dwProcessId,
        )
    };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful OpenProcess transferred one owned handle to us.
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: process is live with query access, and all four outputs are writable.
    if unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let started = found.ProcessStartTime;
    // SAFETY: GetCurrentProcess returns a pseudo-handle that is always valid for this process.
    let own = executable(unsafe { GetCurrentProcess() })?;
    let verified = (created.dwLowDateTime, created.dwHighDateTime)
        == (started.dwLowDateTime, started.dwHighDateTime)
        && ipc::process_sid(process.as_raw_handle())? == ipc::current_sid()?
        && autostart_logic::is_herdvia(&executable(process.as_raw_handle())?, &own)
        && !process_exited(&process, Duration::ZERO)?;
    Ok(verified.then_some(process))
}

/// The full path of a process's executable. `process` needs query access.
fn executable(process: HANDLE) -> io::Result<String> {
    let mut name = vec![0_u16; 32_768];
    let mut length = name.len() as u32;
    // SAFETY: process is live with query access; name is writable and length holds its size
    // in UTF-16 units.
    if unsafe {
        QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, name.as_mut_ptr(), &mut length)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(String::from_utf16_lossy(&name[..length as usize]))
}

/// Ends a process that `pipe_server` or `herdvia_process` verified. Exit code 0 tells a
/// supervisor that its agent was stopped on purpose.
fn end_process(process: &OwnedHandle) -> io::Result<()> {
    if process_exited(process, Duration::ZERO)? {
        return Ok(());
    }
    // SAFETY: process owns a handle opened with PROCESS_TERMINATE.
    if unsafe { TerminateProcess(process.as_raw_handle(), 0) } == 0 {
        let err = io::Error::last_os_error();
        // A process that is ending already refuses this.
        return if process_exited(process, WAIT)? {
            Ok(())
        } else {
            Err(err)
        };
    }
    if !process_exited(process, WAIT)? {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "a herdvia process did not end within 5 seconds",
        ));
    }
    Ok(())
}

fn process_exited(process: &OwnedHandle, wait: Duration) -> io::Result<bool> {
    // SAFETY: process is a live owned handle with PROCESS_SYNCHRONIZE access.
    match unsafe { WaitForSingleObject(process.as_raw_handle(), wait.as_millis() as u32) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

fn start_detached(mut command: Vec<u16>) -> io::Result<()> {
    // Resolve the system conhost explicitly instead of searching the caller's cwd.
    let mut application = vec![0_u16; 32_768];
    // SAFETY: application is writable and its length is supplied in UTF-16 units.
    let length =
        unsafe { GetSystemDirectoryW(application.as_mut_ptr(), application.len() as u32) } as usize;
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    if length >= application.len() {
        return Err(io::Error::other("system directory path is too long"));
    }
    application.truncate(length);
    application.extend("\\conhost.exe".encode_utf16().chain([0]));
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    // A terminal host (Herdr, sshd) may run this console in a kill-on-close job;
    // measured: an agent started from a Herdr terminal died when that terminal
    // ended. Leave the job when it allows breakaway, otherwise start inside it.
    let mut flags = DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB;
    loop {
        // SAFETY: application and command are NUL-terminated and live for the call;
        // command is writable. Output structures are correctly initialized. No
        // handles (including standard handles) are inherited, STARTF_USESTDHANDLES
        // is unset, and DETACHED_PROCESS separates the child from this console.
        if unsafe {
            CreateProcessW(
                application.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                0,
                flags,
                null(),
                null(),
                &startup,
                &mut info,
            )
        } != 0
        {
            break;
        }
        let err = io::Error::last_os_error();
        if flags & CREATE_BREAKAWAY_FROM_JOB == 0
            || err.raw_os_error() != Some(ERROR_ACCESS_DENIED as i32)
        {
            return Err(err);
        }
        eprintln!(
            "herdvia: warning: this terminal does not let the agent outlive it; the agent may stop when the terminal closes and will start again at the next logon"
        );
        flags = DETACHED_PROCESS;
    }
    // SAFETY: successful CreateProcessW returned two distinct owned handles;
    // closing them releases our references without terminating the detached child.
    unsafe {
        drop(OwnedHandle::from_raw_handle(info.hThread));
        drop(OwnedHandle::from_raw_handle(info.hProcess));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        process::Child,
    };
    use windows_sys::Win32::System::Threading::GetPriorityClass;

    #[test]
    fn raise_priority_moves_this_process_above_normal() {
        raise_priority().unwrap();
        // SAFETY: GetCurrentProcess returns a pseudo-handle that is always valid.
        let class = unsafe { GetPriorityClass(GetCurrentProcess()) };
        assert_eq!(class, ABOVE_NORMAL_PRIORITY_CLASS);
    }

    const CHILD_DIR: &str = "HERDVIA_TEST_CHILD_DIR";
    const CHILD_LOCK: &str = "HERDVIA_TEST_CHILD_LOCK";
    const CHILD_PIPE: &str = "HERDVIA_TEST_CHILD_PIPE";

    /// Not a test by itself: the process that the tests below start and end. Holds a lock file
    /// and serves one pipe instance without ever accepting, as a stuck agent does.
    #[test]
    fn child_process() {
        let Some(dir) = env::var_os(CHILD_DIR) else {
            return;
        };
        let _lock = ipc::hold_lock(dir.as_ref(), &env::var(CHILD_LOCK).unwrap()).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime = runtime.enter();
        let _pipe = env::var(CHILD_PIPE)
            .ok()
            .map(|name| ipc::create_pipe(&name, &ipc::current_sid().unwrap(), true).unwrap());
        println!("ready");
        thread::sleep(Duration::from_secs(60));
    }

    /// Ends the child when a test fails.
    struct Holder(Child);

    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl Holder {
        /// Runs `child_process` in `exe`, a copy of this test binary, until it is ready.
        fn start(exe: &Path, startup: &Startup, lock: &str, pipe: bool) -> Self {
            let mut command = Command::new(exe);
            command
                .args([
                    "--exact",
                    "launchd::tests::child_process",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD_DIR, &startup.dir)
                .env(CHILD_LOCK, lock)
                .stdout(Stdio::piped());
            if pipe {
                command.env(CHILD_PIPE, &startup.pipe);
            }
            let mut child = Self(command.spawn().unwrap());
            let output = BufReader::new(child.0.stdout.take().unwrap());
            assert!(
                output
                    .lines()
                    .any(|line| line.unwrap().trim_end().ends_with("ready"))
            );
            child
        }
    }

    /// A data folder and a pipe name of its own, never the default ones.
    fn test_startup() -> (tempfile::TempDir, Startup) {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("herdvia");
        ipc::prepare_dir(&dir).unwrap();
        let name = temp.path().file_name().unwrap().to_string_lossy();
        let pipe = format!(r"\\.\pipe\herdvia-test-{}-{name}", std::process::id());
        (temp, Startup { pipe, dir })
    }

    #[tokio::test]
    async fn stop_ends_the_supervisor_found_by_its_lock_file() {
        let (_temp, startup) = test_startup();
        // Nothing runs, and the lock file does not exist.
        assert!(startup.agent().await.unwrap().is_none());
        assert!(!startup.supervised().unwrap());
        startup.stop(Ok(None)).await.unwrap();
        let exe = env::current_exe().unwrap();
        let mut child = Holder::start(&exe, &startup, ipc::SUPERVISOR_LOCK, false);
        // This process has the file open too, but is not one to end.
        let _open = ipc::open_lock(&startup.dir, ipc::SUPERVISOR_LOCK).unwrap();
        assert_eq!(startup.holders(ipc::SUPERVISOR_LOCK).unwrap().len(), 1);
        assert!(startup.supervised().unwrap());
        startup.stop(Ok(None)).await.unwrap();
        assert_eq!(child.0.wait().unwrap().code(), Some(0));
        ipc::hold_lock(&startup.dir, ipc::SUPERVISOR_LOCK).unwrap();
    }

    #[tokio::test]
    async fn stop_ends_the_supervisor_after_a_failed_agent_lookup() {
        let (_temp, startup) = test_startup();
        let exe = env::current_exe().unwrap();
        let mut child = Holder::start(&exe, &startup, ipc::SUPERVISOR_LOCK, false);
        let failed = Err(io::Error::other("lookup"));
        startup.stop(failed).await.unwrap();
        assert_eq!(child.0.wait().unwrap().code(), Some(0));
    }

    #[test]
    fn an_agent_whose_supervisor_has_ended_does_not_start() {
        let (agent, supervisor) = io::pipe().unwrap();
        check_supervisor(agent.as_raw_handle()).unwrap();
        drop(supervisor);
        let err = check_supervisor(agent.as_raw_handle()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");
    }

    #[tokio::test]
    async fn a_holder_that_is_not_a_herdvia_is_not_ended() {
        let (temp, startup) = test_startup();
        let exe = temp.path().join("herdvia-backup.exe");
        fs::copy(env::current_exe().unwrap(), &exe).unwrap();
        let mut child = Holder::start(&exe, &startup, ipc::SUPERVISOR_LOCK, false);
        let path = startup.dir.join(ipc::SUPERVISOR_LOCK);
        assert!(
            file_users(&path)
                .unwrap()
                .iter()
                .any(|found| found.dwProcessId == child.0.id())
        );
        // It has the file locked too, so stop cannot tell that no supervisor is left.
        let err = startup.stop(Ok(None)).await.unwrap_err();
        assert!(err.to_string().contains("could not be identified"), "{err}");
        assert!(child.0.try_wait().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_reused_pid_is_not_opened() {
        let (_temp, startup) = test_startup();
        let exe = env::current_exe().unwrap();
        let child = Holder::start(&exe, &startup, ipc::AGENT_LOCK, false);
        let mut found = file_users(&startup.dir.join(ipc::AGENT_LOCK))
            .unwrap()
            .into_iter()
            .find(|found| found.dwProcessId == child.0.id())
            .unwrap();
        assert!(herdvia_process(&found).unwrap().is_some());
        found.ProcessStartTime.dwLowDateTime ^= 1;
        assert!(herdvia_process(&found).unwrap().is_none());
    }

    #[tokio::test]
    async fn stop_ends_an_agent_whether_or_not_its_pipe_has_a_free_instance() {
        for busy in [false, true] {
            let (_temp, startup) = test_startup();
            let exe = env::current_exe().unwrap();
            let mut child = Holder::start(&exe, &startup, ipc::AGENT_LOCK, true);
            let client = if busy {
                let mut client = ipc::connect_named(&startup.pipe).await.unwrap();
                let err = ipc::connect_named(&startup.pipe).await.unwrap_err();
                assert_eq!(err.raw_os_error(), Some(ERROR_PIPE_BUSY as i32));
                // A client waits for an answer and closes its end when the agent is gone.
                Some(tokio::spawn(async move {
                    let _ = tokio::io::AsyncReadExt::read_u8(&mut client).await;
                }))
            } else {
                None
            };
            let agent = startup.agent().await.unwrap();
            assert_eq!(agent.as_ref().unwrap().len(), 1, "busy: {busy}");
            startup.stop(Ok(agent)).await.unwrap();
            assert_eq!(child.0.wait().unwrap().code(), Some(0), "busy: {busy}");
            assert!(startup.agent().await.unwrap().is_none());
            if let Some(client) = client {
                client.await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn a_busy_pipe_without_a_known_holder_is_an_error() {
        let (_temp, startup) = test_startup();
        // Served by this process, which holds no agent.lock.
        let _server = ipc::create_pipe(&startup.pipe, &ipc::current_sid().unwrap(), true).unwrap();
        let _client = ipc::connect_named(&startup.pipe).await.unwrap();
        let err = startup.agent().await.unwrap_err();
        assert!(err.to_string().contains("could not be identified"), "{err}");
    }
}
