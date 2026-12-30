//! Shared-mode render capture. Only the audio worker touches the COM interfaces.
//! Samples stay in the short FFT ring and only quantized magnitudes leave this worker.
use super::spectrum::{Analyzer, BANDS};
use std::time::{Duration, Instant};
use windows::core::GUID;
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IMMDevice, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL};

#[derive(Clone, Copy)]
enum Sample {
    Float,
    Pcm16,
    Pcm24,
    Pcm32,
}

impl Sample {
    fn read(self, data: &[u8]) -> f32 {
        match self {
            Self::Float => {
                let f = f32::from_le_bytes(data[..4].try_into().unwrap());
                if f.is_finite() {
                    f.clamp(-4., 4.)
                } else {
                    0.
                }
            }
            Self::Pcm16 => i16::from_le_bytes([data[0], data[1]]) as f32 / 32768.,
            Self::Pcm24 => i32::from_le_bytes([0, data[0], data[1], data[2]]) as f32 / 2147483648.,
            Self::Pcm32 => i32::from_le_bytes(data[..4].try_into().unwrap()) as f32 / 2147483648.,
        }
    }
}

struct Format {
    rate: u32,
    stride: usize,
    bytes: usize,
    sample: Sample,
}

impl Format {
    // SAFETY: caller supplies the complete allocation returned by GetMixFormat.
    unsafe fn parse(ptr: *const WAVEFORMATEX) -> Option<Self> {
        let f = unsafe { *ptr };
        let tag = match f.wFormatTag {
            0xfffe if f.cbSize >= 22 => {
                let sub = unsafe { (*ptr.cast::<WAVEFORMATEXTENSIBLE>()).SubFormat };
                match sub {
                    s if s == GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71) => 3,
                    s if s == GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71) => 1,
                    _ => return None,
                }
            }
            tag => tag,
        };
        let sample = match (tag, f.wBitsPerSample) {
            (3, 32) => Sample::Float,
            (1, 16) => Sample::Pcm16,
            (1, 24) => Sample::Pcm24,
            (1, 32) => Sample::Pcm32,
            _ => return None,
        };
        let bytes = f.wBitsPerSample as usize / 8;
        let stride = f.nBlockAlign as usize;
        let rate = f.nSamplesPerSec;
        if !(8000..=384000).contains(&rate) || stride == 0 || stride != bytes * f.nChannels as usize {
            return None;
        }
        Some(Self {
            rate,
            stride,
            bytes,
            sample,
        })
    }

    fn stereo(&self, frame: &[u8]) -> (f32, f32) {
        let mut pair = [0.; 2];
        for (i, channel) in frame.chunks_exact(self.bytes).enumerate() {
            pair[i % 2] += self.sample.read(channel);
        }
        (pair[0], pair[1])
    }
}

pub(super) struct Loopback {
    capture: IAudioCaptureClient,
    client: IAudioClient,
    format: Format,
    analyzer: Analyzer,
    last_packet: Instant,
    last_power: [f32; BANDS],
}

impl Loopback {
    pub(super) fn open(device: &IMMDevice) -> Option<Self> {
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).ok()?;
            let ptr = client.GetMixFormat().ok()?;
            if ptr.is_null() {
                return None;
            }
            let format = Format::parse(ptr).filter(|_| {
                client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK,
                        1_000_000,
                        0,
                        ptr,
                        None,
                    )
                    .is_ok()
            });
            CoTaskMemFree(Some(ptr.cast()));
            let format = format?;
            let capture = client.GetService().ok()?;
            let analyzer = Analyzer::new(format.rate);
            client.Start().ok()?;
            Some(Self {
                capture,
                client,
                format,
                analyzer,
                last_packet: Instant::now(),
                last_power: [0.; BANDS],
            })
        }
    }

    pub(super) fn read(&mut self) -> windows::core::Result<[f32; BANDS]> {
        let f = &self.format;
        let mut received = false;
        let mut had_audio = false;
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let (mut data, mut count, mut flags) = (std::ptr::null_mut(), 0, 0);
                self.capture.GetBuffer(&mut data, &mut count, &mut flags, None, None)?;
                if count == 0 {
                    break;
                }
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    self.analyzer.silence(count as usize);
                } else {
                    had_audio = true;
                    // GetBuffer owns count complete frames until the matching ReleaseBuffer.
                    let bytes = std::slice::from_raw_parts(data, count as usize * f.stride);
                    for frame in bytes.chunks_exact(f.stride) {
                        self.analyzer.push(f.stereo(frame));
                    }
                }
                self.capture.ReleaseBuffer(count)?;
                received = true;
            }
        }
        // An idle render endpoint may stop delivering packets altogether. Skip FFT on purely silent
        // packets once `last_power` has already drained to zero.
        if received {
            self.last_packet = Instant::now();
            if had_audio || self.last_power != [0.; BANDS] {
                self.last_power = self.analyzer.power();
            }
        } else if self.last_packet.elapsed() > Duration::from_millis(45) {
            if self.last_power != [0.; BANDS] {
                self.analyzer.clear();
                self.last_power = [0.; BANDS];
            }
        }
        Ok(self.last_power)
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_validate_stride_and_decode_signed_samples() {
        let mut f = WAVEFORMATEX {
            wFormatTag: 1,
            nChannels: 2,
            nSamplesPerSec: 48000,
            wBitsPerSample: 24,
            nBlockAlign: 6,
            ..Default::default()
        };
        let format = unsafe { Format::parse(&f) }.unwrap();
        assert_eq!(format.stereo(&[0, 0, 128, 0, 0, 64]), (-1., 0.5));
        f.nBlockAlign = 4;
        assert!(unsafe { Format::parse(&f) }.is_none());
        assert_eq!(Sample::Float.read(&f32::NAN.to_le_bytes()), 0.);
        assert_eq!(Sample::Pcm16.read(&[0, 128]), -1.);
        assert_eq!(Sample::Pcm32.read(&[0, 0, 0, 128]), -1.);
    }
}
