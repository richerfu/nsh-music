//! macOS can leave a headset in its mono hands-free profile after another
//! client briefly changes the device format. Only the CPAL control thread
//! touches CoreAudio here. Never change the user's default input or output.

use super::decision::MACOS_TRANSPORT_BLUETOOTH;
use crate::output::OutputConfig;

pub(super) struct Recovery {
    preferred_rate: u32,
    idle_ticks: u8,
    attempted: bool,
}

impl Recovery {
    pub(super) fn new(transport: u32, requested: OutputConfig) -> Option<Self> {
        // This A2DP/HFP workaround applies to classic Bluetooth music playback.
        if transport != MACOS_TRANSPORT_BLUETOOTH || !requested.is_music_format() {
            return None;
        }
        Some(Self {
            preferred_rate: requested.sample_rate,
            idle_ticks: 0,
            attempted: false,
        })
    }

    pub(super) fn suspend(&mut self) {
        self.idle_ticks = 0;
    }

    fn should_restore(
        &mut self,
        format: Option<OutputConfig>,
        idle: impl FnOnce() -> bool,
    ) -> bool {
        let Some(format) = format else {
            self.suspend();
            return false;
        };
        if format.channels >= 2 && format.sample_rate >= 44_100 {
            self.preferred_rate = format.sample_rate;
            self.suspend();
            self.attempted = false;
            return false;
        }
        if format.channels != 1 || !matches!(format.sample_rate, 8_000 | 16_000 | 24_000 | 32_000) {
            self.suspend();
            return false;
        }
        if self.attempted || !idle() {
            self.suspend();
            return false;
        }
        self.idle_ticks += 1;
        if self.idle_ticks < 3 {
            return false;
        }
        // Don't fight the OS or another app when the requested rate is refused.
        self.attempted = true;
        true
    }

    fn target_rate(&self, supported: impl Fn(u32) -> bool) -> Option<u32> {
        [self.preferred_rate, 44_100, 48_000]
            .into_iter()
            .find(|&rate| matches!(rate, 44_100 | 48_000) && supported(rate))
    }
}

#[cfg(target_os = "macos")]
mod hal {
    use super::super::platform::{query_default_output_device, query_u32_property};
    use super::{OutputConfig, Recovery};
    use coreaudio_sys::{
        AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID,
        AudioObjectIsPropertySettable, AudioObjectPropertyAddress, AudioObjectSetPropertyData,
        AudioStreamBasicDescription, AudioValueRange,
        kAudioDevicePropertyAvailableNominalSampleRates, kAudioDevicePropertyNominalSampleRate,
        kAudioDevicePropertyStreamFormat, kAudioHardwarePropertyProcessObjectList,
        kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject, kAudioProcessPropertyDevices,
        kAudioProcessPropertyIsRunningInput, kAudioProcessPropertyIsRunningOutput,
        kAudioProcessPropertyPID,
    };
    use std::{mem, ptr};

    fn address(selector: u32) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        }
    }

    // Only called with CoreAudio POD types matching the property selector.
    unsafe fn read<T: Default + Copy>(
        id: AudioObjectID,
        addr: AudioObjectPropertyAddress,
    ) -> Option<Vec<T>> {
        let mut size = 0;
        if unsafe { AudioObjectGetPropertyDataSize(id, &addr, 0, ptr::null(), &mut size) } != 0
            || size == 0
            || !(size as usize).is_multiple_of(mem::size_of::<T>())
        {
            return None;
        }
        let mut values = vec![T::default(); size as usize / mem::size_of::<T>()];
        let expected = size;
        let status = unsafe {
            AudioObjectGetPropertyData(
                id,
                &addr,
                0,
                ptr::null(),
                &mut size,
                values.as_mut_ptr().cast(),
            )
        };
        (status == 0 && size == expected).then_some(values)
    }

    fn format(id: AudioObjectID) -> Option<OutputConfig> {
        if query_default_output_device() != id {
            return None;
        }
        let mut addr = address(kAudioDevicePropertyStreamFormat);
        addr.mScope = kAudioObjectPropertyScopeOutput;
        let mut desc = AudioStreamBasicDescription::default();
        let mut size = size_of_val(&desc) as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                id,
                &addr,
                0,
                ptr::null(),
                &mut size,
                ptr::addr_of_mut!(desc).cast(),
            )
        };
        (status == 0 && size as usize == size_of_val(&desc)).then_some(OutputConfig {
            sample_rate: desc.mSampleRate as u32,
            channels: desc.mChannelsPerFrame as u16,
        })
    }

    fn can_restore(device: AudioObjectID) -> bool {
        // A headset can expose different IDs for input and output. Defer for
        // ANY capture, missing process data or macOS without these properties.
        // Also verify that this process is actually playing to the device.
        let addr = address(kAudioHardwarePropertyProcessObjectList);
        let Some(ids) = (unsafe { read::<AudioObjectID>(kAudioObjectSystemObject, addr) }) else {
            return false;
        };
        let input = address(kAudioProcessPropertyIsRunningInput);
        if ids
            .iter()
            .any(|&id| query_u32_property(id, &input) != Some(0))
        {
            return false;
        }
        let pid = address(kAudioProcessPropertyPID);
        let Some(&process) = ids
            .iter()
            .find(|&&id| query_u32_property(id, &pid) == Some(std::process::id()))
        else {
            return false;
        };
        let mut outputs = address(kAudioProcessPropertyDevices);
        outputs.mScope = kAudioObjectPropertyScopeOutput;
        query_u32_property(process, &address(kAudioProcessPropertyIsRunningOutput)) == Some(1)
            && unsafe { read::<AudioObjectID>(process, outputs) }
                .is_some_and(|ids| ids.contains(&device))
    }

    impl Recovery {
        pub(in super::super) fn poll(&mut self, device: AudioObjectID) {
            let current = format(device);
            if !self.should_restore(current, || can_restore(device)) {
                return;
            }
            let rates = address(kAudioDevicePropertyAvailableNominalSampleRates);
            let Some(ranges) = (unsafe { read::<AudioValueRange>(device, rates) }) else {
                return;
            };
            let Some(rate) = self.target_rate(|rate| {
                ranges
                    .iter()
                    .any(|range| (range.mMinimum..=range.mMaximum).contains(&f64::from(rate)))
            }) else {
                return;
            };
            let addr = address(kAudioDevicePropertyNominalSampleRate);
            let mut writable = 0;
            if unsafe { AudioObjectIsPropertySettable(device, &addr, &mut writable) } != 0
                || writable == 0
            {
                return;
            }
            if !can_restore(device) || format(device) != current {
                // The route or microphone changed during the queries. No
                // write was attempted. Require another complete idle window.
                self.attempted = false;
                self.suspend();
                return;
            }
            let hz = f64::from(rate);
            let status = unsafe {
                AudioObjectSetPropertyData(
                    device,
                    &addr,
                    0,
                    ptr::null(),
                    size_of_val(&hz) as u32,
                    ptr::addr_of!(hz).cast(),
                )
            };
            log::info!(
                "CoreAudio Bluetooth stereo recovery: device={device} target={rate}Hz status={status}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::decision::{MACOS_TRANSPORT_BLUETOOTH_LE, MACOS_TRANSPORT_USB};
    use super::*;

    const MUSIC: OutputConfig = OutputConfig {
        sample_rate: 44_100,
        channels: 2,
    };
    const VOICE: OutputConfig = OutputConfig {
        sample_rate: 16_000,
        channels: 1,
    };

    #[test]
    fn only_check_classic_bluetooth_music_and_known_voice_formats() {
        for transport in [MACOS_TRANSPORT_BLUETOOTH_LE, MACOS_TRANSPORT_USB] {
            assert!(Recovery::new(transport, MUSIC).is_none());
        }
        assert!(Recovery::new(MACOS_TRANSPORT_BLUETOOTH, VOICE).is_none());
        let mut recovery = Recovery::new(MACOS_TRANSPORT_BLUETOOTH, MUSIC).unwrap();
        for format in [
            None,
            Some(MUSIC),
            Some(OutputConfig {
                channels: 2,
                ..VOICE
            }),
            Some(OutputConfig {
                channels: 1,
                ..MUSIC
            }),
        ] {
            assert!(!recovery.should_restore(format, || panic!("unexpected process query")));
        }
    }

    #[test]
    fn require_consecutive_idle_checks_and_only_attempt_once_per_downgrade() {
        let mut recovery = Recovery::new(MACOS_TRANSPORT_BLUETOOTH, MUSIC).unwrap();
        let idle = |r: &mut Recovery| r.should_restore(Some(VOICE), || true);
        assert!(!idle(&mut recovery));
        assert!(!idle(&mut recovery));
        // Capture in progress or an unreadable process list both veto a write.
        assert!(!recovery.should_restore(Some(VOICE), || false));
        assert!(!idle(&mut recovery));
        assert!(!idle(&mut recovery));
        recovery.suspend();
        assert!(!idle(&mut recovery));
        assert!(!idle(&mut recovery));
        assert!(idle(&mut recovery));
        for _ in 0..5 {
            assert!(!recovery.should_restore(Some(VOICE), || panic!("already attempted")));
        }
        assert!(!recovery.should_restore(Some(MUSIC), || true));
        assert!(!idle(&mut recovery));
        assert!(!idle(&mut recovery));
        assert!(idle(&mut recovery));
    }

    #[test]
    fn prefer_last_supported_stereo_rate() {
        let mut recovery = Recovery::new(MACOS_TRANSPORT_BLUETOOTH, MUSIC).unwrap();
        let stereo = OutputConfig {
            sample_rate: 48_000,
            ..MUSIC
        };
        assert_eq!(recovery.target_rate(|_| true), Some(44_100));
        assert!(!recovery.should_restore(Some(stereo), || false));
        assert_eq!(recovery.target_rate(|_| true), Some(48_000));
        assert_eq!(recovery.target_rate(|rate| rate == 44_100), Some(44_100));
        assert_eq!(recovery.target_rate(|rate| rate == 16_000), None);
    }
}
