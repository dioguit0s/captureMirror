// Som do PC para os clipes, entregue ao renderer em blocos de 10 ms (float 32,
// 48 kHz, estéreo intercalado).
//
// No Electron isso vinha do getDisplayMedia. No WebView2 ele abriria o seletor de
// tela do Edge a cada abertura, então o loopback passou para cá.
//
// Dois modos:
// - Sem apps excluídos: loopback da saída padrão, tudo o que toca no PC.
// - Com apps excluídos: um loopback por processo (Windows 10 2004 ou mais novo)
//   para cada app com som que não está na lista, mais o próprio Capture Mirror,
//   que toca o som da placa. O Windows não tem um "tudo menos estes", só "menos
//   este um", por isso a mistura é feita aqui.
//
// Os streams por processo entregam 10 ms a cada 10 ms, mesmo em silêncio, com o
// carimbo QPC exato de cada pacote. A mistura alinha os apps por esse carimbo e
// solta cada bloco assim que todos chegaram nele.

use super::apps;
use super::wasapi::{self, AudioError};
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tauri::ipc::{Channel, InvokeResponseBody};
use windows::core::{implement, Interface, HRESULT};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    eConsole, eRender, ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient,
    IAudioClient, IAudioSessionManager2, IMMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects};
use windows::Win32::System::Variant::VT_BLOB;

const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
const CHUNK_FRAMES: usize = 480;
// 200 ms de buffer no Windows: o thread lê a cada 5 ms, então sobra folga.
const BUFFER_HNS: i64 = 2_000_000;
// Um app que parou de entregar há mais que isto não segura os outros.
const LAG_FRAMES: i64 = 48 * 60;
// Atraso maior que a fila do worklet seria descartado lá: pula direto.
const MAX_BEHIND_FRAMES: i64 = 48 * 100;
// Buraco maior que 1 s no carimbo: recomeça a fila daquele app.
const MAX_GAP_FRAMES: i64 = RATE as i64;
// Arredondamento do carimbo entre pacotes seguidos.
const SLACK_FRAMES: i64 = 4;
// De quanto em quanto tempo as sessões são revistas. Um app que começa a tocar
// entra no clipe em até este tempo.
const REFRESH_EVERY: Duration = Duration::from_secs(1);
// WaitForMultipleObjects aceita 64 handles; dois são do controle.
const MAX_STREAMS: usize = 60;

struct Event(HANDLE);
// O evento do Windows pode ser sinalizado de qualquer thread.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

/// Lista de apps fora do clipe, mudada pela UI e lida pela thread do loopback.
struct Filter {
    excluded: Mutex<Vec<String>>,
    version: AtomicU64,
    /// Sinalizado quando a lista muda ou o loopback para.
    wake: Event,
}

impl Filter {
    fn snapshot(&self) -> (u64, Vec<String>) {
        let list = self.excluded.lock().unwrap();
        (self.version.load(Ordering::Acquire), list.clone())
    }

    fn is_empty(&self) -> bool {
        self.excluded.lock().unwrap().is_empty()
    }

    fn wake(&self) {
        unsafe {
            let _ = SetEvent(self.wake.0);
        }
    }
}

pub struct Loopback {
    running: Mutex<Option<Arc<AtomicBool>>>,
    filter: Arc<Filter>,
}

impl Loopback {
    pub fn new() -> Loopback {
        let wake = unsafe { CreateEventW(None, false, false, None) }.expect("evento do loopback");
        Loopback {
            running: Mutex::new(None),
            filter: Arc::new(Filter { excluded: Mutex::new(Vec::new()), version: AtomicU64::new(0), wake: Event(wake) }),
        }
    }

    pub fn start(&self, channel: Channel<InvokeResponseBody>) {
        self.stop();
        let running = Arc::new(AtomicBool::new(true));
        *self.running.lock().unwrap() = Some(running.clone());
        let filter = self.filter.clone();
        std::thread::Builder::new()
            .name("loopback".into())
            .spawn(move || {
                // A janela fechou ou recarregou: para de capturar.
                let mut emit = |body: Vec<u8>| channel.send(InvokeResponseBody::Raw(body)).is_ok();
                run(&running, &filter, &mut emit);
            })
            .expect("thread do loopback");
    }

    pub fn stop(&self) {
        if let Some(running) = self.running.lock().unwrap().take() {
            running.store(false, Ordering::Relaxed);
            self.filter.wake();
        }
    }

    /// ids: executáveis em minúsculas ("spotify.exe").
    pub fn set_excluded(&self, ids: Vec<String>) {
        let mut ids: Vec<String> = ids.into_iter().map(|id| id.to_lowercase()).collect();
        ids.sort();
        ids.dedup();
        {
            let mut list = self.filter.excluded.lock().unwrap();
            if *list == ids {
                return;
            }
            *list = ids;
            self.filter.version.fetch_add(1, Ordering::AcqRel);
        }
        self.filter.wake();
    }
}

fn float_format() -> WAVEFORMATEX {
    let block = CHANNELS * 4;
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: CHANNELS,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * block as u32,
        nBlockAlign: block,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

/// Quem recebe os blocos. false: não quer mais (a janela fechou).
type Emit<'a> = dyn FnMut(Vec<u8>) -> bool + 'a;

fn run(running: &AtomicBool, filter: &Arc<Filter>, emit: &mut Emit) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut emit = |body: Vec<u8>| {
        let ok = emit(body);
        if !ok {
            running.store(false, Ordering::Relaxed);
        }
        ok
    };
    while running.load(Ordering::Relaxed) {
        // Saída padrão trocada ou serviço de áudio reiniciado: reabre.
        // Também volta aqui quando a lista de excluídos esvazia ou deixa de estar vazia.
        let result = unsafe {
            if filter.is_empty() {
                capture_output(running, filter, &mut emit)
            } else {
                capture_apps(running, filter, &mut emit)
            }
        };
        if let Err(error) = result {
            eprintln!("loopback: {} {}", error.name, error.message);
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

// --- Modo 1: a saída padrão inteira -------------------------------------------

unsafe fn capture_output(running: &AtomicBool, filter: &Filter, emit: &mut Emit) -> Result<(), AudioError> {
    let enumerator = wasapi::enumerator()?;
    let speakers = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
    let client: IAudioClient = speakers.Activate(CLSCTX_ALL, None)?;
    let format = float_format();
    let block = format.nBlockAlign as usize;
    client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
        BUFFER_HNS,
        0,
        &format,
        None,
    )?;
    let capture: IAudioCaptureClient = client.GetService()?;
    client.Start()?;
    let mut pending: Vec<u8> = Vec::with_capacity(CHUNK_FRAMES * block * 2);
    let result = (|| -> Result<(), AudioError> {
        while running.load(Ordering::Relaxed) && filter.is_empty() {
            std::thread::sleep(Duration::from_millis(5));
            loop {
                let packet = capture.GetNextPacketSize()?;
                if packet == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let bytes = frames as usize * block;
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    pending.resize(pending.len() + bytes, 0);
                } else {
                    pending.extend_from_slice(std::slice::from_raw_parts(data, bytes));
                }
                capture.ReleaseBuffer(frames)?;
            }
            let chunk = CHUNK_FRAMES * block;
            while pending.len() >= chunk {
                let rest = pending.split_off(chunk);
                let body = std::mem::replace(&mut pending, rest);
                if !emit(body) {
                    break;
                }
            }
        }
        Ok(())
    })();
    let _ = client.Stop();
    result
}

// --- Modo 2: só os apps fora da lista ---------------------------------------

/// Quadro absoluto (a 48 kHz) de um carimbo QPC, que vem em unidades de 100 ns.
fn frame_at(qpc: u64) -> i64 {
    (qpc as i64 * 6 + 625).div_euclid(1250)
}

struct Stream {
    pid: u32,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: HANDLE,
    /// Amostras intercaladas ainda não misturadas; a primeira é do quadro `start`.
    samples: VecDeque<f32>,
    start: i64,
    /// Fim do que já chegou deste app, para saber se ele está atrasado.
    received: Option<i64>,
}

impl Stream {
    unsafe fn open(pid: u32) -> Result<Stream, AudioError> {
        let client = activate_process_loopback(pid)?;
        let event = CreateEventW(None, false, false, None)?;
        let stream = (|| -> Result<(IAudioCaptureClient,), AudioError> {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                BUFFER_HNS,
                0,
                &float_format(),
                None,
            )?;
            client.SetEventHandle(event)?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok((capture,))
        })();
        match stream {
            Ok((capture,)) => Ok(Stream { pid, client, capture, event, samples: VecDeque::new(), start: 0, received: None }),
            Err(error) => {
                let _ = CloseHandle(event);
                Err(error)
            }
        }
    }

    fn frames(&self) -> usize {
        self.samples.len() / CHANNELS as usize
    }

    fn end(&self) -> i64 {
        self.start + self.frames() as i64
    }

    /// Lê os pacotes que chegaram e os põe na fila, na posição do carimbo.
    unsafe fn read(&mut self) -> windows::core::Result<()> {
        let channels = CHANNELS as usize;
        loop {
            if self.capture.GetNextPacketSize()? == 0 {
                return Ok(());
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut qpc = 0u64;
            self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
            let count = frames as usize;
            let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null();
            let mut at = match self.received {
                Some(received) if flags & (AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32) != 0 => received,
                _ => frame_at(qpc),
            };
            if let Some(received) = self.received {
                if (at - received).abs() <= SLACK_FRAMES {
                    at = received;
                }
            }
            self.received = Some(at + count as i64);

            // Encaixa o pacote depois do que está na fila.
            let mut skip = 0usize;
            if self.samples.is_empty() {
                self.start = at;
            } else {
                let end = self.end();
                if at > end + MAX_GAP_FRAMES {
                    self.samples.clear();
                    self.start = at;
                } else if at > end {
                    self.samples.extend(std::iter::repeat_n(0.0, (at - end) as usize * channels));
                } else if at < end {
                    skip = ((end - at) as usize).min(count);
                }
            }
            if silent {
                self.samples.extend(std::iter::repeat_n(0.0, (count - skip) * channels));
            } else {
                let values = std::slice::from_raw_parts(data as *const f32, count * channels);
                self.samples.extend(&values[skip * channels..]);
            }
            self.capture.ReleaseBuffer(frames)?;

            // Nunca deveria passar de 1 s: a mistura consome tudo até o mais lento.
            let limit = RATE as usize * channels;
            if self.samples.len() > limit {
                let extra = (self.samples.len() - limit) / channels;
                self.samples.drain(..extra * channels);
                self.start += extra as i64;
            }
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activation(Arc<(Mutex<bool>, Condvar)>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activation_Impl {
    fn ActivateCompleted(
        &self,
        _operation: windows::core::Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let (done, signal) = &*self.0;
        *done.lock().unwrap() = true;
        signal.notify_all();
        Ok(())
    }
}

/// Abre o loopback de um processo e dos filhos dele.
unsafe fn activate_process_loopback(pid: u32) -> Result<IAudioClient, AudioError> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // O blob aponta para a pilha: nada de PropVariantClear nele.
    let mut variant = ManuallyDrop::new(PROPVARIANT::default());
    let inner = &mut *variant.Anonymous.Anonymous;
    inner.vt = VT_BLOB;
    inner.Anonymous.blob.cbSize = std::mem::size_of_val(&params) as u32;
    inner.Anonymous.blob.pBlobData = &params as *const _ as *mut u8;

    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let handler: IActivateAudioInterfaceCompletionHandler = Activation(state.clone()).into();
    let operation =
        ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&*variant), &handler)?;
    let (done, signal) = &*state;
    let (finished, _) = signal
        .wait_timeout_while(done.lock().unwrap(), Duration::from_secs(3), |finished| !*finished)
        .unwrap();
    if !*finished {
        return Err(AudioError::new("AbortError", format!("loopback do processo {pid} não abriu")));
    }
    let mut result = HRESULT(0);
    let mut interface = None;
    operation.GetActivateResult(&mut result, &mut interface)?;
    result.ok()?;
    let interface = interface.ok_or_else(|| AudioError::new("AbortError", "loopback do processo sem interface"))?;
    Ok(interface.cast()?)
}

/// Gerenciador de sessões da saída padrão, refeito quando ela muda.
///
/// Sem IAudioSessionNotification de propósito: com o aviso de sessão nova
/// registrado, abrir o loopback de um app que está tocando (o Windows cria uma
/// sessão neste processo) e depois listar as sessões trava o GetSessionEnumerator
/// para sempre. Reproduzido no Windows 10 22H2; sem o aviso, nunca. As sessões
/// são revistas por consulta, a cada REFRESH_EVERY.
struct Sessions {
    device: String,
    manager: IAudioSessionManager2,
}

impl Sessions {
    unsafe fn open(enumerator: &IMMDeviceEnumerator) -> Result<Sessions, AudioError> {
        let speakers = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let manager: IAudioSessionManager2 = speakers.Activate(CLSCTX_ALL, None)?;
        Ok(Sessions { device: wasapi::device_id(&speakers), manager })
    }

    unsafe fn is_current(&self, enumerator: &IMMDeviceEnumerator) -> bool {
        enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .is_ok_and(|speakers| wasapi::device_id(&speakers) == self.device)
    }
}

unsafe fn capture_apps(running: &AtomicBool, filter: &Arc<Filter>, emit: &mut Emit) -> Result<(), AudioError> {
    let enumerator = wasapi::enumerator()?;
    let mut sessions = Sessions::open(&enumerator)?;
    let mut streams: Vec<Stream> = Vec::new();
    let mut cursor: Option<i64> = None;
    let mut version = None;
    let mut next_refresh = Instant::now();

    while running.load(Ordering::Relaxed) {
        let (current, excluded) = filter.snapshot();
        if excluded.is_empty() {
            return Ok(());
        }
        if version != Some(current) || Instant::now() >= next_refresh {
            version = Some(current);
            next_refresh = Instant::now() + REFRESH_EVERY;
            if !sessions.is_current(&enumerator) {
                sessions = Sessions::open(&enumerator)?;
            }
            refresh(&sessions.manager, &excluded, &mut streams)?;
        }
        let mut handles = vec![filter.wake.0];
        handles.extend(streams.iter().map(|stream| stream.event));
        let woke = WaitForMultipleObjects(&handles, false, 20);
        if woke.0 == 0 {
            // A lista de excluídos mudou: revê as sessões já.
            next_refresh = Instant::now();
        }

        let mut failed = false;
        streams.retain_mut(|stream| match stream.read() {
            Ok(()) => true,
            Err(error) => {
                eprintln!("loopback do processo {}: {error}", stream.pid);
                failed = true;
                false
            }
        });
        if failed {
            next_refresh = Instant::now();
        }
        // Sem o próprio app (o som da placa), recomeça tudo.
        if streams.first().is_none_or(|stream| stream.pid != std::process::id()) {
            return Err(AudioError::new("AbortError", "loopback do Capture Mirror caiu"));
        }

        for chunk in mix(&mut streams, &mut cursor) {
            if !emit(chunk) {
                break;
            }
        }
    }
    Ok(())
}

/// Fecha os streams de quem saiu da lista e abre os de quem entrou.
unsafe fn refresh(
    manager: &IAudioSessionManager2,
    excluded: &[String],
    streams: &mut Vec<Stream>,
) -> Result<(), AudioError> {
    let targets = apps::capture_targets(manager, excluded)?;
    streams.retain(|stream| targets.contains(&stream.pid));
    for (index, &pid) in targets.iter().enumerate() {
        if streams.iter().any(|stream| stream.pid == pid) || streams.len() >= MAX_STREAMS {
            continue;
        }
        match Stream::open(pid) {
            // O próprio app fica sempre no começo.
            Ok(stream) if index == 0 => streams.insert(0, stream),
            Ok(stream) => streams.push(stream),
            // Sem o som da placa não há clipe com som: volta e tenta de novo.
            Err(error) if index == 0 => return Err(error),
            Err(error) => eprintln!("loopback do processo {pid}: {} {}", error.name, error.message),
        }
    }
    Ok(())
}

/// Soma os apps em blocos de 10 ms até onde todos já entregaram.
fn mix(streams: &mut [Stream], cursor: &mut Option<i64>) -> Vec<Vec<u8>> {
    let channels = CHANNELS as usize;
    let mut chunks = Vec::new();
    let Some(newest) = streams.iter().filter_map(|stream| stream.received).max() else { return chunks };
    // Quem parou de entregar não segura os outros.
    let Some(ready) = streams
        .iter()
        .filter_map(|stream| stream.received)
        .filter(|&received| received >= newest - LAG_FRAMES)
        .min()
    else {
        return chunks;
    };
    let position = cursor.get_or_insert_with(|| {
        streams.iter().filter(|stream| stream.received.is_some()).map(|stream| stream.start).min().unwrap_or(ready)
    });
    if ready - *position > MAX_BEHIND_FRAMES {
        *position = ready - CHUNK_FRAMES as i64;
    }
    while ready - *position >= CHUNK_FRAMES as i64 {
        let mut out = vec![0f32; CHUNK_FRAMES * channels];
        for stream in streams.iter_mut() {
            // Descarta o que ficou para trás (chegou depois de o bloco sair).
            if stream.start < *position {
                let old = ((*position - stream.start) as usize).min(stream.frames());
                stream.samples.drain(..old * channels);
                stream.start += old as i64;
            }
            if stream.samples.is_empty() {
                continue;
            }
            let offset = stream.start - *position;
            if offset >= CHUNK_FRAMES as i64 {
                continue;
            }
            let offset = offset as usize;
            let take = (CHUNK_FRAMES - offset).min(stream.frames());
            for (slot, value) in out[offset * channels..(offset + take) * channels]
                .iter_mut()
                .zip(stream.samples.drain(..take * channels))
            {
                *slot += value;
            }
            stream.start += take as i64;
        }
        *position += CHUNK_FRAMES as i64;
        chunks.push(out.iter().flat_map(|value| value.clamp(-1.0, 1.0).to_le_bytes()).collect());
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[f32]) -> f64 {
        (samples.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>() / samples.len().max(1) as f64).sqrt()
    }

    /// Captura de verdade do PC. Rodar com algo tocando:
    /// LOOPBACK_EXCLUDE=chrome.exe cargo test live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live() {
        let seconds: u64 = std::env::var("LOOPBACK_SECONDS").ok().and_then(|v| v.parse().ok()).unwrap_or(4);
        let loopback = Loopback::new();
        let excluded: Vec<String> = std::env::var("LOOPBACK_EXCLUDE")
            .unwrap_or_default()
            .split(',')
            .filter(|id| !id.is_empty())
            .map(String::from)
            .collect();
        loopback.set_excluded(excluded.clone());
        let running = Arc::new(AtomicBool::new(true));
        let stopper = running.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(seconds));
            stopper.store(false, Ordering::Relaxed);
        });
        let started = Instant::now();
        let mut samples: Vec<f32> = Vec::new();
        let mut gaps: Vec<f64> = Vec::new();
        let mut last = Instant::now();
        let mut emit = |body: Vec<u8>| {
            gaps.push(last.elapsed().as_secs_f64() * 1000.0);
            last = Instant::now();
            samples.extend(body.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
            true
        };
        run(&running, &loopback.filter, &mut emit);
        let elapsed = started.elapsed().as_secs_f64();
        let frames = samples.len() / 2;
        gaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p = |q: f64| gaps.get(((gaps.len() as f64 - 1.0) * q) as usize).copied().unwrap_or(0.0);
        println!("excluídos: {excluded:?}");
        println!("quadros: {frames} em {elapsed:.2} s ({:.1}% do tempo real)", frames as f64 / (elapsed * 48000.0) * 100.0);
        println!("intervalo entre blocos (ms): p50 {:.1} p95 {:.1} p99 {:.1} max {:.1}", p(0.5), p(0.95), p(0.99), p(1.0));
        println!("rms: {:.5}  pico: {:.4}", rms(&samples), samples.iter().fold(0f32, |a, &b| a.max(b.abs())));
        if let Ok(path) = std::env::var("LOOPBACK_WAV") {
            let mut wav = Vec::new();
            let data = (samples.len() * 4) as u32;
            wav.extend(b"RIFF");
            wav.extend((36 + data).to_le_bytes());
            wav.extend(b"WAVEfmt ");
            wav.extend(16u32.to_le_bytes());
            wav.extend(3u16.to_le_bytes());
            wav.extend(2u16.to_le_bytes());
            wav.extend(48000u32.to_le_bytes());
            wav.extend((48000u32 * 8).to_le_bytes());
            wav.extend(8u16.to_le_bytes());
            wav.extend(32u16.to_le_bytes());
            wav.extend(b"data");
            wav.extend(data.to_le_bytes());
            wav.extend(samples.iter().flat_map(|v| v.to_le_bytes()));
            std::fs::write(path, wav).unwrap();
        }
    }
}
