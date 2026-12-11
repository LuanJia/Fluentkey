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
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let shared = status.clone();
        thread::spawn(move || unsafe {
            let initialized = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let mut voice: Option<ISpVoice> = None;
            loop {
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(Command::Play(text)) => {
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
                        *shared.lock().unwrap() = Status {
                            playing: result.is_ok(),
                            error: result
                                .err()
                                .map(|_| "无法朗读，请在 Windows 设置中安装英语语音后重试".into()),
                        };
                    }
                    Ok(Command::Stop) => {
                        if let Some(v) = &voice {
                            let _ = v.Speak(
                                PCWSTR::null(),
                                (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0) as u32,
                                None,
                            );
                        }
                        *shared.lock().unwrap() = Status::default();
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                if shared.lock().unwrap().playing {
                    if let Some(v) = &voice {
                        let mut status = SPVOICESTATUS::default();
                        if v.GetStatus(&mut status, std::ptr::null_mut()).is_err()
                            || status.dwRunningState == SPRS_DONE.0 as u32
                        {
                            shared.lock().unwrap().playing = false;
                        }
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
