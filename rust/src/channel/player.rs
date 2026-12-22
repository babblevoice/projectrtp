// Player (soundsoup) — port of projectrtpsoundsoup.{cpp,h}.
//
// A soundsoup is a playlist: a sequence of files, each with optional
// start/stop trim and per-file loop count, plus an overall loop count for the
// whole list. Used by `channel.play(...)`.
//
// JSON→struct conversion lives at the JS boundary (channel/mod.rs); this
// module takes already-parsed `SoundSoupSpec` values so playback concerns
// aren't tangled with parsing concerns.

use std::path::PathBuf;

use super::super::soundfile::WavReader;

/// The channel's canonical output rate — everything downstream (G.711,
/// iLBC, G.722 at its 8 kHz shim) operates at this sample rate.
const OUTPUT_SR: u32 = 8000;

#[derive(Debug, Clone)]
pub struct SoundSoupFileSpec {
    /// Pick one encoding to prefer; unused for now — WavReader handles PCM-16.
    pub path: PathBuf,
    pub start_ms: Option<u64>,
    pub stop_ms: Option<u64>,
    pub max_loops: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct SoundSoupSpec {
    pub files: Vec<SoundSoupFileSpec>,
    /// `None` = play once. `Some(0)` = infinite. `Some(n)` = n overall loops.
    pub overall_loops: Option<u32>,
    pub interrupt: bool,
}

pub struct Player {
    spec: SoundSoupSpec,
    index: usize,
    reader: Option<WavReader>,
    file_loop: u32,
    overall_loop: u32,
    finished: bool,
    /// Paused players hold their position (file index, loop counts, read
    /// offset) and emit no frames until resumed — unlike `StopPlay`, which
    /// destroys the player. Lets a controller pause a prompt while it
    /// classifies a capture, then resume rather than restart.
    paused: bool,
    /// Samples remaining before the current file's `stop_ms` boundary. `None`
    /// when the current file has no stop trim (read until EOF). Decremented
    /// each successful read; when it hits 0 we advance like an EOF.
    remaining_samples: Option<u64>,
    /// Current file's sample rate. Used for resampling to the channel's
    /// output rate (8 kHz) — stored separately so the ratio is a single
    /// integer division rather than a Reader lookup on the hot path.
    source_sr: u32,
    /// Whether any sample has been read since the play last came round to
    /// repeat itself. See `repeats_silence`.
    heard_since_repeat: bool,
}

/// One chunk of decoded audio (interleaved if multi-channel).
#[allow(dead_code)]
pub struct PlayFrame {
    pub samples: Vec<i16>,
    pub end_of_file: bool,
    pub end_of_soup: bool,
}

impl Player {
    pub fn new(spec: SoundSoupSpec) -> Self {
        Self {
            spec,
            index: 0,
            reader: None,
            file_loop: 0,
            overall_loop: 0,
            finished: false,
            paused: false,
            remaining_samples: None,
            source_sr: 8000,
            heard_since_repeat: false,
        }
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }
    pub fn interrupts(&self) -> bool {
        self.spec.interrupt
    }
    pub fn is_paused(&self) -> bool {
        self.paused
    }
    /// Returns true when this call changed the paused state (used to decide
    /// whether a paused/resumed event is owed).
    pub fn set_paused(&mut self, paused: bool) -> bool {
        if self.paused == paused || self.finished {
            return false;
        }
        self.paused = paused;
        true
    }

    /// Read up to `samples_wanted` 16-bit samples, advancing through files
    /// and loops as needed. Returns fewer samples only when the soup finishes.
    pub async fn read(&mut self, samples_wanted: usize) -> PlayFrame {
        let mut out = Vec::with_capacity(samples_wanted);
        let mut end_of_file = false;
        let mut end_of_soup = false;

        while out.len() < samples_wanted && !self.finished {
            if self.reader.is_none() && !self.open_current().await {
                end_of_soup = true;
                break;
            }

            // For a 16 kHz (or higher) source we read `ratio` source samples
            // per output sample and decimate. `remaining_samples` is in
            // SOURCE samples so cap still applies at the source side.
            let ratio = (self.source_sr / OUTPUT_SR).max(1) as usize;
            let want_out = samples_wanted - out.len();
            let mut need_src = want_out.saturating_mul(ratio);
            if let Some(rem) = self.remaining_samples {
                if rem == 0 {
                    self.reader = None;
                    self.remaining_samples = None;
                    self.advance().await;
                    continue;
                }
                need_src = need_src.min(rem as usize);
            }
            let read = self
                .reader
                .as_mut()
                .unwrap()
                .read_samples(need_src)
                .await
                .unwrap_or_default();

            if read.is_empty() {
                // EOF for this file.
                end_of_file = true;
                self.reader = None;
                self.remaining_samples = None;
                self.advance().await;
                continue;
            }
            self.heard_since_repeat = true;
            if let Some(rem) = self.remaining_samples.as_mut() {
                *rem = rem.saturating_sub(read.len() as u64);
            }
            // Naive decimation. For 8 kHz source (ratio 1) this is a no-op.
            // For 16 kHz source (ratio 2) we take every other sample — loses
            // high-frequency detail (no anti-alias filter), but matches the
            // test expectation that a 52 s 16 kHz clip plays for 52 s at the
            // RTP rate rather than 26 s.
            if ratio == 1 {
                out.extend(read);
            } else {
                out.extend(read.into_iter().step_by(ratio));
            }
        }

        PlayFrame {
            samples: out,
            end_of_file,
            end_of_soup: end_of_soup || self.finished,
        }
    }

    async fn open_current(&mut self) -> bool {
        let spec = match self.spec.files.get(self.index) {
            Some(s) => s.clone(),
            None => {
                self.finished = true;
                return false;
            }
        };
        let mut reader = match WavReader::open(&spec.path).await {
            Ok(r) => r,
            Err(_) => {
                self.finished = true;
                return false;
            }
        };
        if let Some(start) = spec.start_ms {
            let _ = reader.seek_ms(start).await;
        }
        self.source_sr = reader.header().sample_rate.max(OUTPUT_SR);
        // If a stop_ms is set, compute the per-sample-rate remaining window
        // so `read()` caps at that many samples for this file iteration.
        self.remaining_samples = match (spec.start_ms, spec.stop_ms) {
            (_, None) => None,
            (start, Some(stop)) => {
                let sr = reader.header().sample_rate as u64;
                let start = start.unwrap_or(0);
                if stop > start {
                    Some((stop - start) * sr / 1000)
                } else {
                    Some(0)
                }
            }
        };
        self.reader = Some(reader);
        true
    }

    async fn advance(&mut self) {
        let cur = match self.spec.files.get(self.index).cloned() {
            Some(s) => s,
            None => {
                self.finished = true;
                return;
            }
        };
        self.file_loop += 1;

        let file_done = match cur.max_loops {
            // Some(0) = infinite loop (matches JS `{ loop: true }`);
            // Some(n) = play n times; None = play once and move on.
            Some(0) => false,
            Some(n) => self.file_loop >= n,
            None => true,
        };

        if !file_done {
            // A file that loops for ever is all that plays from now on.
            if cur.max_loops == Some(0) && self.repeats_silence() {
                self.finished = true;
            }
            // Re-open same file for next iteration.
            self.reader = None;
            return;
        }

        self.file_loop = 0;
        self.index += 1;

        if self.index >= self.spec.files.len() {
            self.overall_loop += 1;
            let done = match self.spec.overall_loops {
                None => true,     // play-once
                Some(0) => false, // infinite
                Some(n) => self.overall_loop >= n,
            };
            if done || self.repeats_silence() {
                self.finished = true;
            } else {
                self.index = 0;
            }
        }
    }

    /// Called where the play is about to repeat what it has just played: the
    /// whole list wraps round, or a file that loops for ever comes round
    /// again. Returns true if no sample has been read since the last such
    /// point, and clears the flag for the next one.
    ///
    /// RTP-42: a repeat plays the same files with the same trims, so if they
    /// gave no samples (an empty wav, or a trim with nothing in it) they
    /// never will. `read()` would go round for ever without returning and
    /// freeze the channel's tick, so the play ends instead, as it does when
    /// a file cannot be opened. A per-file loop with a count is part of the
    /// pass, so it is never a repeat point on its own.
    fn repeats_silence(&mut self) -> bool {
        let silent = !self.heard_since_repeat;
        self.heard_since_repeat = false;
        silent
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::soundfile::WavWriter;
    use std::path::Path;

    async fn make_wav(name: &str, samples: &[i16]) -> PathBuf {
        let p = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&p);
        let mut w = WavWriter::create(&p, 1, 8000).await.unwrap();
        w.write_samples(samples).await.unwrap();
        w.close().unwrap();
        p
    }

    #[tokio::test]
    async fn pause_holds_position_and_resume_continues() {
        // Pause must freeze the player in place — the next read after resume
        // continues from exactly where it left off (resume, not restart).
        let mut samples = vec![1i16; 400];
        samples.extend(vec![2i16; 400]);
        let p = make_wav("player_pause.wav", &samples).await;
        let spec = SoundSoupSpec {
            files: vec![SoundSoupFileSpec {
                path: p.clone(),
                start_ms: None,
                stop_ms: None,
                max_loops: None,
            }],
            overall_loops: None,
            interrupt: false,
        };
        let mut pl = Player::new(spec);
        let frame = pl.read(400).await;
        assert!(frame.samples.iter().all(|&s| s == 1));

        // Toggling reports the change; repeats are no-ops (no duplicate events
        // owed). The tick layer stops calling read() while paused.
        assert!(pl.set_paused(true));
        assert!(!pl.set_paused(true));
        assert!(pl.is_paused());
        assert!(pl.set_paused(false));
        assert!(!pl.set_paused(false));

        // Continues from sample 400 — the second half, not the first again.
        let frame = pl.read(400).await;
        assert!(frame.samples.iter().all(|&s| s == 2));
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn plays_single_file_once() {
        let p = make_wav("player_single.wav", &vec![1i16; 800]).await;
        let spec = SoundSoupSpec {
            files: vec![SoundSoupFileSpec {
                path: p.clone(),
                start_ms: None,
                stop_ms: None,
                max_loops: None,
            }],
            overall_loops: None,
            interrupt: false,
        };
        let mut pl = Player::new(spec);
        let frame = pl.read(800).await;
        assert_eq!(frame.samples.len(), 800);
        assert!(frame.samples.iter().all(|&s| s == 1));
        // Next read should find the soup finished.
        let frame = pl.read(800).await;
        assert!(frame.end_of_soup);
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn loops_overall_count() {
        let p = make_wav("player_loop.wav", &[7i16; 100]).await;
        let spec = SoundSoupSpec {
            files: vec![SoundSoupFileSpec {
                path: p.clone(),
                start_ms: None,
                stop_ms: None,
                max_loops: None,
            }],
            overall_loops: Some(3),
            interrupt: false,
        };
        let mut pl = Player::new(spec);

        let mut total = 0;
        loop {
            let frame = pl.read(50).await;
            total += frame.samples.len();
            if frame.end_of_soup && frame.samples.is_empty() {
                break;
            }
        }
        assert_eq!(total, 300, "3 loops × 100 samples");
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn advances_through_multiple_files() {
        let p1 = make_wav("player_multi1.wav", &[11i16; 100]).await;
        let p2 = make_wav("player_multi2.wav", &[22i16; 100]).await;
        let spec = SoundSoupSpec {
            files: vec![
                SoundSoupFileSpec {
                    path: p1.clone(),
                    start_ms: None,
                    stop_ms: None,
                    max_loops: None,
                },
                SoundSoupFileSpec {
                    path: p2.clone(),
                    start_ms: None,
                    stop_ms: None,
                    max_loops: None,
                },
            ],
            overall_loops: None,
            interrupt: false,
        };
        let mut pl = Player::new(spec);
        let frame = pl.read(200).await;
        assert_eq!(frame.samples.len(), 200);
        // First 100 = 11, next 100 = 22.
        assert!(frame.samples[..100].iter().all(|&s| s == 11));
        assert!(frame.samples[100..].iter().all(|&s| s == 22));
        let _ = std::fs::remove_file(&p1);
        let _ = std::fs::remove_file(&p2);
    }

    // ---- RTP-42: a looping play that yields no audio must end, not spin ----

    /// A wav with a header and no samples, as babble-rtp writes when it
    /// cannot fetch a prompt.
    async fn make_empty_wav(name: &str) -> PathBuf {
        let p = make_wav(name, &[]).await;
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 44, "header only");
        let r = WavReader::open(&p).await.expect("a valid header");
        assert_eq!(r.header().subchunksize, 0);
        p
    }

    fn entry(path: &Path, max_loops: Option<u32>) -> SoundSoupFileSpec {
        SoundSoupFileSpec {
            path: path.to_path_buf(),
            start_ms: None,
            stop_ms: None,
            max_loops,
        }
    }

    fn trimmed(
        path: &Path,
        start_ms: u64,
        stop_ms: Option<u64>,
        max_loops: Option<u32>,
    ) -> SoundSoupFileSpec {
        SoundSoupFileSpec {
            start_ms: Some(start_ms),
            stop_ms,
            ..entry(path, max_loops)
        }
    }

    fn soup(files: Vec<SoundSoupFileSpec>, overall_loops: Option<u32>) -> SoundSoupSpec {
        SoundSoupSpec {
            files,
            overall_loops,
            interrupt: false,
        }
    }

    /// Read 20 ms frames until the soup ends or `limit` samples are out. The
    /// timeout makes a spinning `read()` fail the test instead of hanging it.
    async fn drain(pl: &mut Player, limit: usize) -> Vec<i16> {
        let mut out = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while out.len() < limit {
                let frame = pl.read(160.min(limit - out.len())).await;
                out.extend(frame.samples);
                if frame.end_of_soup {
                    break;
                }
            }
        })
        .await
        .expect("Player::read never returned: it is spinning (RTP-42)");
        out
    }

    async fn assert_ends_without_audio(spec: SoundSoupSpec) {
        let mut pl = Player::new(spec);
        let out = drain(&mut pl, usize::MAX).await;
        assert!(out.is_empty());
        assert!(pl.is_finished());
    }

    #[tokio::test]
    async fn looping_soup_of_empty_files_ends() {
        // The production case: hold music whose every file came back empty.
        let p = make_empty_wav("player_rtp42_soup.wav").await;
        let files = (0..4).map(|_| entry(&p, None)).collect();
        assert_ends_without_audio(soup(files, Some(0))).await;
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn empty_file_looping_forever_ends() {
        let p = make_empty_wav("player_rtp42_file.wav").await;
        assert_ends_without_audio(soup(vec![entry(&p, Some(0))], None)).await;
        assert_ends_without_audio(soup(vec![entry(&p, Some(0))], Some(0))).await;
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn empty_trim_looping_forever_ends() {
        // stop <= start leaves nothing to read: `remaining_samples` is
        // Some(0) and the file advances without reading.
        let p = make_wav("player_rtp42_trim.wav", &[5i16; 800]).await; // 100 ms
        for stop in [50, 40] {
            // The file loops for ever, then the soup does.
            let file = trimmed(&p, 50, Some(stop), Some(0));
            assert_ends_without_audio(soup(vec![file], None)).await;
            let file = trimmed(&p, 50, Some(stop), None);
            assert_ends_without_audio(soup(vec![file], Some(0))).await;
        }
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn start_past_end_looping_forever_ends() {
        let p = make_wav("player_rtp42_start.wav", &[5i16; 800]).await; // 100 ms
        for stop in [None, Some(500)] {
            // The file loops for ever, then the soup does.
            let file = trimmed(&p, 200, stop, Some(0));
            assert_ends_without_audio(soup(vec![file], None)).await;
            let file = trimmed(&p, 200, stop, None);
            assert_ends_without_audio(soup(vec![file], Some(0))).await;
        }
        let _ = std::fs::remove_file(&p);
    }

    #[tokio::test]
    async fn audio_then_empty_file_looping_forever_plays_the_audio_then_ends() {
        let real = make_wav("player_rtp42_then_real.wav", &[7i16; 100]).await;
        let empty = make_empty_wav("player_rtp42_then_empty.wav").await;
        for overall in [None, Some(0)] {
            let files = vec![entry(&real, None), entry(&empty, Some(0))];
            let mut pl = Player::new(soup(files, overall));
            let out = drain(&mut pl, usize::MAX).await;
            assert_eq!(out, vec![7i16; 100]);
            assert!(pl.is_finished());
        }
        let _ = std::fs::remove_file(&real);
        let _ = std::fs::remove_file(&empty);
    }

    #[tokio::test]
    async fn looping_soup_with_an_empty_file_keeps_playing() {
        let real = make_wav("player_rtp42_mix_real.wav", &[7i16; 100]).await;
        let empty = make_empty_wav("player_rtp42_mix_empty.wav").await;
        for files in [
            vec![entry(&empty, None), entry(&real, None)],
            vec![entry(&real, None), entry(&empty, None)],
            // A finite per-file loop is part of the pass, so all 100 empty
            // iterations go by before the real file, every pass.
            vec![entry(&empty, Some(100)), entry(&real, None)],
        ] {
            let mut pl = Player::new(soup(files, Some(0)));
            let out = drain(&mut pl, 1000).await;
            assert_eq!(out, vec![7i16; 1000], "ten passes, all audio");
            assert!(!pl.is_finished());
        }
        let _ = std::fs::remove_file(&real);
        let _ = std::fs::remove_file(&empty);
    }

    #[tokio::test]
    async fn empty_file_with_finite_loops_reaches_the_next_file() {
        let real = make_wav("player_rtp42_finite_real.wav", &[7i16; 100]).await;
        let empty = make_empty_wav("player_rtp42_finite_empty.wav").await;
        let files = vec![entry(&empty, Some(3)), entry(&real, None)];
        let mut pl = Player::new(soup(files, None));
        assert_eq!(drain(&mut pl, usize::MAX).await, vec![7i16; 100]);
        assert!(pl.is_finished());
        let _ = std::fs::remove_file(&real);
        let _ = std::fs::remove_file(&empty);
    }

    #[tokio::test]
    async fn file_looping_forever_with_audio_keeps_playing() {
        let p = make_wav("player_rtp42_forever.wav", &[7i16; 800]).await; // 100 ms
        for spec in [
            entry(&p, Some(0)),
            // 10..20 ms is 80 samples a pass.
            trimmed(&p, 10, Some(20), Some(0)),
        ] {
            let mut pl = Player::new(soup(vec![spec], None));
            let out = drain(&mut pl, 2000).await;
            assert_eq!(out, vec![7i16; 2000]);
            assert!(!pl.is_finished());
        }
        let _ = std::fs::remove_file(&p);
    }
}
