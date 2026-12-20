// Apps que tocam som no PC, vistos pelas sessões de áudio da saída padrão.
//
// Um app é identificado pelo nome do executável em minúsculas ("discord.exe").
// É o que fica salvo na lista de apps fora dos clipes.

use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use windows::core::{Interface, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    eConsole, eRender, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator,
};
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

// O WebView2 toca o som de outros apps: o som vale como do app que o abriu.
const WEBVIEW: &str = "msedgewebview2.exe";
// Pais de pid reaproveitado podem formar ciclos. Nenhuma árvore real é tão funda.
const MAX_DEPTH: usize = 32;

#[derive(Clone, Serialize)]
pub struct AudioApp {
    pub id: String,
    pub name: String,
    /// Tocando agora (sessão ativa), e não só aberta.
    pub active: bool,
}

struct Process {
    parent: u32,
    exe: String,
}

/// Foto dos processos: pai e executável de cada um.
pub struct Processes(HashMap<u32, Process>);

impl Processes {
    pub fn snapshot() -> Processes {
        let mut map = HashMap::new();
        unsafe {
            let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return Processes(map) };
            let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut ok = Process32FirstW(snapshot, &mut entry).is_ok();
            while ok {
                let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let exe = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
                map.insert(entry.th32ProcessID, Process { parent: entry.th32ParentProcessID, exe });
                ok = Process32NextW(snapshot, &mut entry).is_ok();
            }
            let _ = CloseHandle(snapshot);
        }
        Processes(map)
    }

    /// O próprio pid e os ancestrais, do mais próximo ao mais distante.
    fn lineage(&self, pid: u32) -> Vec<u32> {
        let mut chain = vec![pid];
        let mut current = pid;
        while chain.len() < MAX_DEPTH {
            let Some(process) = self.0.get(&current) else { break };
            let parent = process.parent;
            if parent == 0 || chain.contains(&parent) {
                break;
            }
            chain.push(parent);
            current = parent;
        }
        chain
    }

    pub fn in_tree(&self, pid: u32, root: u32) -> bool {
        self.lineage(pid).contains(&root)
    }

    /// pid do app dono do som: o próprio processo, ou quem abriu o WebView2.
    fn owner(&self, pid: u32) -> Option<u32> {
        self.lineage(pid).into_iter().find(|candidate| self.0.get(candidate).is_some_and(|p| p.exe != WEBVIEW))
    }

    pub fn app_id(&self, pid: u32) -> Option<String> {
        self.owner(pid).and_then(|owner| self.0.get(&owner)).map(|p| p.exe.clone())
    }
}

/// Uma sessão de áudio de um processo (as de som do sistema ficam de fora).
pub struct SessionInfo {
    pub pid: u32,
    pub active: bool,
}

/// Gerenciador de sessões da saída padrão.
pub fn session_manager(enumerator: &IMMDeviceEnumerator) -> windows::core::Result<IAudioSessionManager2> {
    unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?.Activate(CLSCTX_ALL, None) }
}

pub fn sessions(manager: &IAudioSessionManager2) -> windows::core::Result<Vec<SessionInfo>> {
    let mut list = Vec::new();
    unsafe {
        let sessions = manager.GetSessionEnumerator()?;
        for i in 0..sessions.GetCount()? {
            let Ok(session) = sessions.GetSession(i) else { continue };
            let Ok(control) = session.cast::<IAudioSessionControl2>() else { continue };
            // S_OK quer dizer "é a sessão de sons do sistema"; S_FALSE, que não.
            if control.IsSystemSoundsSession() == HRESULT(0) {
                continue;
            }
            let pid = control.GetProcessId().unwrap_or(0);
            if pid == 0 {
                continue;
            }
            let active = session.GetState().is_ok_and(|state| state == AudioSessionStateActive);
            list.push(SessionInfo { pid, active });
        }
    }
    Ok(list)
}

/// Os apps com som na saída padrão, menos o próprio Capture Mirror.
pub fn list(enumerator: &IMMDeviceEnumerator) -> windows::core::Result<Vec<AudioApp>> {
    let own = std::process::id();
    let processes = Processes::snapshot();
    let mut apps: Vec<AudioApp> = Vec::new();
    for session in sessions(&session_manager(enumerator)?)? {
        if processes.in_tree(session.pid, own) {
            continue;
        }
        let Some(owner) = processes.owner(session.pid) else { continue };
        let Some(id) = processes.app_id(owner) else { continue };
        match apps.iter_mut().find(|app| app.id == id) {
            Some(app) => app.active |= session.active,
            None => apps.push(AudioApp { name: display_name(owner, &id), id, active: session.active }),
        }
    }
    apps.sort_by_key(|app| app.name.to_lowercase());
    Ok(apps)
}

/// Os processos a capturar para o clipe: cada sessão fora da lista de excluídos,
/// sem repetir quem já entra pela árvore de outro. O próprio app vem primeiro.
pub fn capture_targets(manager: &IAudioSessionManager2, excluded: &[String]) -> windows::core::Result<Vec<u32>> {
    let own = std::process::id();
    let processes = Processes::snapshot();
    let mut wanted: HashSet<u32> = HashSet::new();
    for session in sessions(manager)? {
        if processes.in_tree(session.pid, own) {
            continue;
        }
        match processes.app_id(session.pid) {
            Some(id) if excluded.contains(&id) => continue,
            // Processo que já fechou: não há o que capturar.
            None => continue,
            _ => {}
        }
        wanted.insert(session.pid);
    }
    // A captura inclui a árvore toda: um filho de outro alvo sairia dobrado.
    let mut targets = vec![own];
    for &pid in &wanted {
        if !processes.lineage(pid).iter().skip(1).any(|ancestor| wanted.contains(ancestor)) {
            targets.push(pid);
        }
    }
    Ok(targets)
}

// Nome do app pela descrição do executável ("Google Chrome"), lido uma vez por caminho.
fn display_name(pid: u32, id: &str) -> String {
    static CACHE: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
    let fallback = || {
        let stem = id.strip_suffix(".exe").unwrap_or(id);
        let mut chars = stem.chars();
        chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
    };
    let Some(path) = image_path(pid) else { return fallback() };
    let mut cache = CACHE.lock().unwrap();
    let cache = cache.get_or_insert_with(HashMap::new);
    cache
        .entry(path.clone())
        .or_insert_with(|| file_description(&path).unwrap_or_else(fallback))
        .clone()
}

fn image_path(pid: u32) -> Option<String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        result.ok()?;
        Some(String::from_utf16_lossy(&buffer[..len as usize]))
    }
}

fn file_description(path: &str) -> Option<String> {
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let size = GetFileVersionInfoSizeW(PCWSTR(wide.as_ptr()), None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(PCWSTR(wide.as_ptr()), None, size, data.as_mut_ptr().cast()).ok()?;
        // Idioma e página de código da primeira tradução do arquivo.
        let mut pointer = std::ptr::null_mut();
        let mut len = 0u32;
        let query: Vec<u16> = "\\VarFileInfo\\Translation\0".encode_utf16().collect();
        if !VerQueryValueW(data.as_ptr().cast(), PCWSTR(query.as_ptr()), &mut pointer, &mut len).as_bool() || len < 4 {
            return None;
        }
        let pair = std::slice::from_raw_parts(pointer as *const u16, 2);
        let key = format!("\\StringFileInfo\\{:04x}{:04x}\\FileDescription\0", pair[0], pair[1]);
        let query: Vec<u16> = key.encode_utf16().collect();
        if !VerQueryValueW(data.as_ptr().cast(), PCWSTR(query.as_ptr()), &mut pointer, &mut len).as_bool() || len == 0 {
            return None;
        }
        let text = std::slice::from_raw_parts(pointer as *const u16, len as usize);
        let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
        let name = String::from_utf16_lossy(&text[..end]).trim().to_string();
        (!name.is_empty()).then_some(name)
    }
}
