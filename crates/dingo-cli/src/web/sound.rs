//! Whether the sound of this computer is on, and how to turn it off. Each system has its own
//! `Speaker`; `dictation` decides when to use it. Linux has none yet, because it has no dictation.

/// The device that plays the sound, usually speakers or headphones.
pub(super) trait Output: Sized {
    /// The device in use at the moment.
    fn current() -> Option<Self>;
    /// `None` when the device has no mute.
    fn is_muted(&self) -> Option<bool>;
    /// Returns whether it worked.
    fn set_muted(&self, muted: bool) -> bool;
}

pub(super) use system::Speaker;

pub(super) const SUPPORTED: bool = cfg!(any(target_os = "macos", windows));

#[cfg(target_os = "macos")]
mod system {
    use std::process::{Command, Stdio};

    /// AppleScript knows only the device in use, so there is nothing to remember.
    pub(crate) struct Speaker;

    impl super::Output for Speaker {
        fn current() -> Option<Self> {
            Some(Self)
        }

        fn is_muted(&self) -> Option<bool> {
            // A device without a mute answers `missing value`.
            run("output muted of (get volume settings)")?.parse().ok()
        }

        fn set_muted(&self, muted: bool) -> bool {
            run(&format!("set volume output muted {muted}")).is_some()
        }
    }

    fn run(script: &str) -> Option<String> {
        let output = Command::new("/usr/bin/osascript")
            .args(["-e", script])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let said = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        output.status.success().then_some(said)
    }
}

#[cfg(windows)]
mod system {
    use windows::core::{Result, HSTRING};
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{
        eMultimedia, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED,
    };

    /// Windows mutes each device by itself. The ID finds the same one again when somebody plugs
    /// in headphones meanwhile.
    pub(crate) struct Speaker {
        id: HSTRING,
    }

    impl super::Output for Speaker {
        fn current() -> Option<Self> {
            with_devices(|devices| unsafe {
                let id = devices
                    .GetDefaultAudioEndpoint(eRender, eMultimedia)?
                    .GetId()?;
                let speaker = Speaker {
                    id: id.to_hstring(),
                };
                CoTaskMemFree(Some(id.0 as *const _));
                Ok(speaker)
            })
        }

        fn is_muted(&self) -> Option<bool> {
            self.with_volume(|volume| unsafe { Ok(volume.GetMute()?.as_bool()) })
        }

        fn set_muted(&self, muted: bool) -> bool {
            self.with_volume(|volume| unsafe { volume.SetMute(muted, std::ptr::null()) })
                .is_some()
        }
    }

    impl Speaker {
        fn with_volume<T>(&self, use_it: impl Fn(IAudioEndpointVolume) -> Result<T>) -> Option<T> {
            with_devices(|devices| unsafe {
                use_it(devices.GetDevice(&self.id)?.Activate(CLSCTX_ALL, None)?)
            })
        }
    }

    /// Every request has a thread of its own, so each call starts and ends COM.
    fn with_devices<T>(use_them: impl Fn(&IMMDeviceEnumerator) -> Result<T>) -> Option<T> {
        struct Com;
        impl Drop for Com {
            fn drop(&mut self) {
                unsafe { CoUninitialize() }
            }
        }
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()?;
            let _com = Com;
            let devices = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            use_them(&devices).ok()
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod system {
    /// Has no value: nothing here can turn the sound off.
    pub(crate) enum Speaker {}

    impl super::Output for Speaker {
        fn current() -> Option<Self> {
            None
        }

        fn is_muted(&self) -> Option<bool> {
            match *self {}
        }

        fn set_muted(&self, _: bool) -> bool {
            match *self {}
        }
    }
}

/// Only asks, so nobody loses the sound. On Windows it proves that the calls reach the system.
#[test]
fn asking_for_the_sound_changes_nothing() {
    let muted = || Speaker::current().and_then(|speaker| speaker.is_muted());
    let before = muted();
    assert_eq!(muted(), before);
    if !SUPPORTED {
        assert_eq!(before, None);
    }
}
