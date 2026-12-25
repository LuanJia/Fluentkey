//! SAPI stays on its own COM thread; playback never blocks the window dispatcher.
use std::{
    sync::{mpsc, Arc, Mutex},
    thread,
    time::Duration,
};
use windows::{
    core::{w, PCWSTR},
    Win32::{Media::Speech::*, System::Com::*},
};

enum Command {
    Play(String),
    Stop,
}
#[derive(Clone, Default)]
pub struct Status {
    pub playing: bool,
    pub error: Option<String>,
}
pub struct Speech {
    tx: mpsc::Sender<Command>,
    status: Arc<Mutex<Status>>,
}
impl Speech {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new() -> Self {
        Self::with_notifier(|| {})
    }
    pub fn with_notifier(on_change: impl Fn() + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let shared = status.clone();
        thread::spawn(move || unsafe {
            let initialized = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let mut voice: Option<ISpVoice> = None;
            let mut playing = false;
            loop {
                // Block indefinitely when idle; poll SAPI completion only while actively playing.
                let cmd = if playing {
                    match rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(cmd) => Some(cmd),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    match rx.recv() {
                        Ok(cmd) => Some(cmd),
                        Err(mpsc::RecvError) => break,
                    }
                };
                match cmd {
                    Some(Command::Play(text)) => {
                        let result = (|| -> windows::core::Result<()> {
                            if !initialized {
                                return Err(windows::core::Error::from_win32());
                            }
                            if voice.is_none() {
                                let created: ISpVoice =
                                    CoCreateInstance(&SpVoice, None, CLSCTX_ALL)?;
                                let category: ISpObjectTokenCategory =
                                    CoCreateInstance(&SpObjectTokenCategory, None, CLSCTX_ALL)?;
                                category.SetId(SPCAT_VOICES, false)?;
                                // Prefer US English; accept other installed English voices.
                                let token = [
                                    w!("Language=409"),
                                    w!("Language=809"),
                                    w!("Language=C09"),
                                    w!("Language=1009"),
                                ]
                                .into_iter()
                                .find_map(|query| {
                                    category
                                        .EnumTokens(query, PCWSTR::null())
                                        .ok()
                                        .and_then(|tokens| tokens.Item(0).ok())
                                })
                                .ok_or_else(windows::core::Error::from_win32)?;
                                created.SetVoice(&token)?;
                                voice = Some(created);
                            }
                            let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
                            voice.as_ref().unwrap().Speak(
                                PCWSTR(wide.as_ptr()),
                                (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0 | SPF_IS_NOT_XML.0) as u32,
                                None,
                            )?;
                            Ok(())
                        })();
                        playing = result.is_ok();
                        *shared.lock().unwrap() = Status {
                            playing,
                            error: result
                                .err()
                                .map(|_| "无法朗读，请在 Windows 设置中安装英语语音后重试".into()),
                        };
                        on_change();
                    }
                    Some(Command::Stop) => {
                        if let Some(v) = &voice {
                            let _ = v.Speak(
                                PCWSTR::null(),
                                (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0) as u32,
                                None,
                            );
                        }
                        let changed = {
                            let mut guard = shared.lock().unwrap();
                            let was_active = guard.playing || guard.error.is_some();
                            *guard = Status::default();
                            was_active
                        };
                        playing = false;
                        if changed {
                            on_change();
                        }
                    }
                    None => {}
                }
                if playing {
                    if let Some(v) = &voice {
                        let mut status = SPVOICESTATUS::default();
                        if v.GetStatus(&mut status, std::ptr::null_mut()).is_err()
                            || status.dwRunningState == SPRS_DONE.0 as u32
                        {
                            playing = false;
                            shared.lock().unwrap().playing = false;
                            on_change();
                        }
                    } else {
                        playing = false;
                        shared.lock().unwrap().playing = false;
                        on_change();
                    }
                }
            }
            if let Some(v) = voice.take() {
                let _ = v.Speak(
                    PCWSTR::null(),
                    (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0) as u32,
                    None,
                );
            }
            if initialized {
                CoUninitialize();
            }
        });
        Self { tx, status }
    }
    pub fn play(&self, text: &str) {
        *self.status.lock().unwrap() = Status {
            playing: true,
            error: None,
        };
        let _ = self.tx.send(Command::Play(text.to_owned()));
    }
    pub fn stop(&self) {
        let _ = self.tx.send(Command::Stop);
    }
    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }
}
impl Drop for Speech {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn idle_worker_exits_cleanly_without_spurious_notifications() {
        let notifications = Arc::new(AtomicUsize::new(0));
        let count = notifications.clone();
        let speech = Speech::with_notifier(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let shared = speech.status.clone();
        thread::sleep(Duration::from_millis(120));
        assert_eq!(notifications.load(Ordering::SeqCst), 0);
        drop(speech);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&shared) > 1 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            Arc::strong_count(&shared),
            1,
            "Idle COM worker must exit promptly on drop"
        );
    }

    #[test]
    #[ignore = "Uses installed Windows English SAPI voice and briefly plays synthetic test text"]
    fn local_voice_play_stop_and_release() {
        let speech = Speech::new();
        speech.play("Hello. This is a Fluent Key speech test. Playback should stop now.");
        thread::sleep(Duration::from_millis(500));
        let status = speech.status();
        assert!(status.error.is_none(), "{:?}", status.error);
        assert!(status.playing);
        speech.stop();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while speech.status().playing && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!speech.status().playing);
        let shared = speech.status.clone();
        drop(speech);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&shared) > 1 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            Arc::strong_count(&shared),
            1,
            "COM worker must exit on window close"
        );
    }
}
