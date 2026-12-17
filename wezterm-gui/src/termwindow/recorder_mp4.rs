//! A small mp4 writer for the recorder: one H.264 track with frames of any
//! duration (a frame is written only when the window changed), and one AAC
//! track. The samples go to the file as they come; the index (`moov`) goes
//! at the end.
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

/// Time units of the video track (per second).
pub const VIDEO_TIMESCALE: u64 = 90_000;
/// Time units of the movie (per second).
const MOVIE_TIMESCALE: u64 = 1000;
const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

#[derive(Default)]
struct Track {
    sizes: Vec<u32>,
    offsets: Vec<u64>,
    /// Video: the time of each frame (VIDEO_TIMESCALE).
    times: Vec<u64>,
    /// Video: the 1-based numbers of the key frames.
    sync: Vec<u32>,
}

pub struct Mp4Writer {
    file: BufWriter<File>,
    position: u64,
    mdat_start: u64,
    width: u32,
    height: u32,
    sps: Vec<u8>,
    pps: Vec<u8>,
    video: Track,
    audio: Track,
    /// The AAC AudioSpecificConfig and the encoder delay (samples).
    audio_config: Vec<u8>,
    audio_delay: u32,
    audio_rate: u32,
    audio_frame: u32,
}

impl Mp4Writer {
    pub fn create(path: &Path, width: u32, height: u32) -> std::io::Result<Self> {
        let mut file = BufWriter::with_capacity(1 << 20, File::create(path)?);
        let mut head = Vec::new();
        boxed(&mut head, b"ftyp", |o| {
            o.extend_from_slice(b"isom");
            u32(o, 0x200);
            for brand in [b"isom", b"iso2", b"avc1", b"mp41"] {
                o.extend_from_slice(brand);
            }
        });
        let mdat_start = head.len() as u64;
        // A 64-bit size, filled in at the end.
        u32(&mut head, 1);
        head.extend_from_slice(b"mdat");
        u64(&mut head, 0);
        file.write_all(&head)?;
        Ok(Self {
            file,
            position: head.len() as u64,
            mdat_start,
            width,
            height,
            sps: Vec::new(),
            pps: Vec::new(),
            video: Track::default(),
            audio: Track::default(),
            audio_config: Vec::new(),
            audio_delay: 0,
            audio_rate: 48_000,
            audio_frame: 1024,
        })
    }

    pub fn video_frames(&self) -> usize {
        self.video.sizes.len()
    }

    pub fn set_audio_config(&mut self, config: &[u8], rate: u32, frame: u32, delay: u32) {
        self.audio_config = config.to_vec();
        self.audio_rate = rate;
        self.audio_frame = frame;
        self.audio_delay = delay;
    }

    /// One encoded frame (Annex B NAL units with start codes) shown from
    /// `time` (VIDEO_TIMESCALE) until the next one.
    pub fn write_video(&mut self, annex_b: &[&[u8]], time: u64) -> std::io::Result<()> {
        let mut sample = Vec::new();
        let mut key = false;
        for nal in annex_b {
            let nal = strip_start_code(nal);
            let Some(&header) = nal.first() else { continue };
            match header & 0x1f {
                7 => {
                    if self.sps.is_empty() {
                        self.sps = nal.to_vec();
                    }
                }
                8 => {
                    if self.pps.is_empty() {
                        self.pps = nal.to_vec();
                    }
                }
                // Access unit delimiters are not used in mp4.
                9 => {}
                kind => {
                    key |= kind == 5;
                    u32(&mut sample, nal.len() as u32);
                    sample.extend_from_slice(nal);
                }
            }
        }
        if sample.is_empty() {
            return Ok(());
        }
        let time = time.max(self.video.times.last().map_or(0, |t| t + 1));
        self.video.times.push(time);
        if key {
            self.video.sync.push(self.video.sizes.len() as u32 + 1);
        }
        let offset = self.write_sample(&sample)?;
        self.video.offsets.push(offset);
        self.video.sizes.push(sample.len() as u32);
        Ok(())
    }

    /// One AAC frame (`audio_frame` samples).
    pub fn write_audio(&mut self, frame: &[u8]) -> std::io::Result<()> {
        let offset = self.write_sample(frame)?;
        self.audio.offsets.push(offset);
        self.audio.sizes.push(frame.len() as u32);
        Ok(())
    }

    fn write_sample(&mut self, data: &[u8]) -> std::io::Result<u64> {
        let offset = self.position;
        self.file.write_all(data)?;
        self.position += data.len() as u64;
        Ok(offset)
    }

    /// Writes the index; `end` is the end of the recording (VIDEO_TIMESCALE).
    pub fn finish(mut self, end: u64) -> std::io::Result<()> {
        let mdat_size = self.position - self.mdat_start;
        let duration_ms = end * MOVIE_TIMESCALE / VIDEO_TIMESCALE;
        let mut moov = Vec::new();
        boxed(&mut moov, b"moov", |o| {
            full(o, b"mvhd", 1, 0, |o| {
                u64(o, 0);
                u64(o, 0);
                u32(o, MOVIE_TIMESCALE as u32);
                u64(o, duration_ms);
                u32(o, 0x0001_0000);
                u16(o, 0x0100);
                o.extend_from_slice(&[0; 10]);
                MATRIX.iter().for_each(|&m| u32(o, m));
                o.extend_from_slice(&[0; 24]);
                u32(o, 3);
            });
            if !self.video.sizes.is_empty() && !self.sps.is_empty() && !self.pps.is_empty() {
                self.video_trak(o, end, duration_ms);
            }
            if !self.audio.sizes.is_empty() && !self.audio_config.is_empty() {
                self.audio_trak(o, duration_ms);
            }
        });
        self.file.write_all(&moov)?;
        self.file.flush()?;
        let file = self.file.get_mut();
        file.seek(SeekFrom::Start(self.mdat_start + 8))?;
        file.write_all(&mdat_size.to_be_bytes())?;
        file.sync_all()
    }

    fn video_trak(&self, o: &mut Vec<u8>, end: u64, duration_ms: u64) {
        let times = &self.video.times;
        let mut durations: Vec<u32> = times.windows(2).map(|w| (w[1] - w[0]) as u32).collect();
        let last = times.last().copied().unwrap_or(0);
        durations.push(end.saturating_sub(last).max(1) as u32);
        let media_duration: u64 = durations.iter().map(|&d| d as u64).sum();
        boxed(o, b"trak", |o| {
            tkhd(o, 1, duration_ms, 0, self.width, self.height);
            boxed(o, b"mdia", |o| {
                mdhd(o, VIDEO_TIMESCALE as u32, media_duration);
                hdlr(o, b"vide", "VideoHandler");
                boxed(o, b"minf", |o| {
                    full(o, b"vmhd", 0, 1, |o| o.extend_from_slice(&[0; 8]));
                    dinf(o);
                    boxed(o, b"stbl", |o| {
                        full(o, b"stsd", 0, 0, |o| {
                            u32(o, 1);
                            boxed(o, b"avc1", |o| {
                                o.extend_from_slice(&[0; 6]);
                                u16(o, 1);
                                o.extend_from_slice(&[0; 16]);
                                u16(o, self.width as u16);
                                u16(o, self.height as u16);
                                u32(o, 0x0048_0000);
                                u32(o, 0x0048_0000);
                                u32(o, 0);
                                u16(o, 1);
                                o.extend_from_slice(&[0; 32]);
                                u16(o, 0x18);
                                u16(o, 0xffff);
                                boxed(o, b"avcC", |o| {
                                    o.push(1);
                                    o.extend_from_slice(&self.sps[1..4]);
                                    o.push(0xff);
                                    o.push(0xe1);
                                    u16(o, self.sps.len() as u16);
                                    o.extend_from_slice(&self.sps);
                                    o.push(1);
                                    u16(o, self.pps.len() as u16);
                                    o.extend_from_slice(&self.pps);
                                });
                            });
                        });
                        stts(o, &durations);
                        full(o, b"stss", 0, 0, |o| {
                            u32(o, self.video.sync.len() as u32);
                            self.video.sync.iter().for_each(|&s| u32(o, s));
                        });
                        sample_tables(o, &self.video);
                    });
                });
            });
        });
    }

    fn audio_trak(&self, o: &mut Vec<u8>, duration_ms: u64) {
        let count = self.audio.sizes.len();
        let media_duration = count as u64 * self.audio_frame as u64;
        let durations = vec![self.audio_frame; count];
        // The encoder delay is cut with an edit list; the track plays for
        // the length of the recording.
        let available_ms = media_duration.saturating_sub(self.audio_delay as u64) * MOVIE_TIMESCALE
            / self.audio_rate as u64;
        let shown_ms = duration_ms.min(available_ms);
        boxed(o, b"trak", |o| {
            tkhd(o, 2, shown_ms, 0x0100, 0, 0);
            boxed(o, b"edts", |o| {
                full(o, b"elst", 1, 0, |o| {
                    u32(o, 1);
                    u64(o, shown_ms);
                    u64(o, self.audio_delay as u64);
                    u16(o, 1);
                    u16(o, 0);
                });
            });
            boxed(o, b"mdia", |o| {
                mdhd(o, self.audio_rate, media_duration);
                hdlr(o, b"soun", "SoundHandler");
                boxed(o, b"minf", |o| {
                    full(o, b"smhd", 0, 0, |o| u32(o, 0));
                    dinf(o);
                    boxed(o, b"stbl", |o| {
                        full(o, b"stsd", 0, 0, |o| {
                            u32(o, 1);
                            boxed(o, b"mp4a", |o| {
                                o.extend_from_slice(&[0; 6]);
                                u16(o, 1);
                                o.extend_from_slice(&[0; 8]);
                                u16(o, 2);
                                u16(o, 16);
                                u32(o, 0);
                                u32(o, self.audio_rate << 16);
                                full(o, b"esds", 0, 0, |o| self.es_descriptor(o));
                            });
                        });
                        stts(o, &durations);
                        sample_tables(o, &self.audio);
                    });
                });
            });
        });
    }

    fn es_descriptor(&self, o: &mut Vec<u8>) {
        let bits = |sizes: &[u32]| -> u32 {
            let bytes: u64 = sizes.iter().map(|&s| s as u64).sum();
            let seconds = (sizes.len() as u64 * self.audio_frame as u64).max(1) as f64 / self.audio_rate as f64;
            (bytes as f64 * 8. / seconds) as u32
        };
        let avg = bits(&self.audio.sizes);
        let max_frame = self.audio.sizes.iter().copied().max().unwrap_or(0);
        let max = (max_frame as u64 * 8 * self.audio_rate as u64 / self.audio_frame as u64) as u32;
        let mut decoder_config = vec![0x40, 0x15];
        decoder_config.extend_from_slice(&max_frame.to_be_bytes()[1..]);
        decoder_config.extend_from_slice(&max.to_be_bytes());
        decoder_config.extend_from_slice(&avg.to_be_bytes());
        descriptor(&mut decoder_config, 5, &self.audio_config);
        let mut es = Vec::new();
        u16(&mut es, 2);
        es.push(0);
        descriptor(&mut es, 4, &decoder_config);
        descriptor(&mut es, 6, &[2]);
        descriptor(o, 3, &es);
    }
}

fn strip_start_code(nal: &[u8]) -> &[u8] {
    let zeros = nal.iter().take_while(|&&b| b == 0).count();
    if zeros >= 2 && nal.get(zeros) == Some(&1) {
        &nal[zeros + 1..]
    } else {
        nal
    }
}

fn descriptor(o: &mut Vec<u8>, tag: u8, body: &[u8]) {
    o.push(tag);
    // The length in 7-bit groups (4 bytes, like most writers).
    let len = body.len() as u32;
    o.extend_from_slice(&[
        0x80 | (len >> 21) as u8 & 0x7f,
        0x80 | (len >> 14) as u8 & 0x7f,
        0x80 | (len >> 7) as u8 & 0x7f,
        len as u8 & 0x7f,
    ]);
    o.extend_from_slice(body);
}

fn tkhd(o: &mut Vec<u8>, id: u32, duration_ms: u64, volume: u16, width: u32, height: u32) {
    full(o, b"tkhd", 1, 3, |o| {
        u64(o, 0);
        u64(o, 0);
        u32(o, id);
        u32(o, 0);
        u64(o, duration_ms);
        o.extend_from_slice(&[0; 8]);
        u16(o, 0);
        u16(o, 0);
        u16(o, volume);
        u16(o, 0);
        MATRIX.iter().for_each(|&m| u32(o, m));
        u32(o, width << 16);
        u32(o, height << 16);
    });
}

fn mdhd(o: &mut Vec<u8>, timescale: u32, duration: u64) {
    full(o, b"mdhd", 1, 0, |o| {
        u64(o, 0);
        u64(o, 0);
        u32(o, timescale);
        u64(o, duration);
        u16(o, 0x55c4); // "und"
        u16(o, 0);
    });
}

fn hdlr(o: &mut Vec<u8>, kind: &[u8; 4], name: &str) {
    full(o, b"hdlr", 0, 0, |o| {
        u32(o, 0);
        o.extend_from_slice(kind);
        o.extend_from_slice(&[0; 12]);
        o.extend_from_slice(name.as_bytes());
        o.push(0);
    });
}

fn dinf(o: &mut Vec<u8>) {
    boxed(o, b"dinf", |o| {
        full(o, b"dref", 0, 0, |o| {
            u32(o, 1);
            full(o, b"url ", 0, 1, |_| {});
        });
    });
}

fn stts(o: &mut Vec<u8>, durations: &[u32]) {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in durations {
        match runs.last_mut() {
            Some((count, delta)) if *delta == d => *count += 1,
            _ => runs.push((1, d)),
        }
    }
    full(o, b"stts", 0, 0, |o| {
        u32(o, runs.len() as u32);
        for (count, delta) in runs {
            u32(o, count);
            u32(o, delta);
        }
    });
}

/// One sample per chunk: sizes and 64-bit offsets.
fn sample_tables(o: &mut Vec<u8>, track: &Track) {
    full(o, b"stsc", 0, 0, |o| {
        u32(o, 1);
        u32(o, 1);
        u32(o, 1);
        u32(o, 1);
    });
    full(o, b"stsz", 0, 0, |o| {
        u32(o, 0);
        u32(o, track.sizes.len() as u32);
        track.sizes.iter().for_each(|&s| u32(o, s));
    });
    full(o, b"co64", 0, 0, |o| {
        u32(o, track.offsets.len() as u32);
        track.offsets.iter().for_each(|&s| u64(o, s));
    });
}

fn boxed(o: &mut Vec<u8>, kind: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
    let start = o.len();
    u32(o, 0);
    o.extend_from_slice(kind);
    body(o);
    let size = (o.len() - start) as u32;
    o[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

fn full(o: &mut Vec<u8>, kind: &[u8; 4], version: u8, flags: u32, body: impl FnOnce(&mut Vec<u8>)) {
    boxed(o, kind, |o| {
        o.push(version);
        o.extend_from_slice(&flags.to_be_bytes()[1..]);
        body(o);
    });
}

fn u16(o: &mut Vec<u8>, v: u16) {
    o.extend_from_slice(&v.to_be_bytes());
}

fn u32(o: &mut Vec<u8>, v: u32) {
    o.extend_from_slice(&v.to_be_bytes());
}

fn u64(o: &mut Vec<u8>, v: u64) {
    o.extend_from_slice(&v.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_codes_are_removed() {
        assert_eq!(strip_start_code(&[0, 0, 0, 1, 0x65, 9]), &[0x65, 9]);
        assert_eq!(strip_start_code(&[0, 0, 1, 0x41]), &[0x41]);
        assert_eq!(strip_start_code(&[0x41, 0]), &[0x41, 0]);
    }

    #[test]
    fn durations_are_run_length_coded() {
        let mut o = Vec::new();
        stts(&mut o, &[3, 3, 3, 7, 3]);
        // size, "stts", version+flags, 3 runs, then (3,3) (1,7) (1,3).
        assert_eq!(&o[12..16], &[0, 0, 0, 3]);
        assert_eq!(&o[16..24], &[0, 0, 0, 3, 0, 0, 0, 3]);
        assert_eq!(&o[24..32], &[0, 0, 0, 1, 0, 0, 0, 7]);
    }
}
