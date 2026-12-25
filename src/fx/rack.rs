//! The chain on the audio side: the plug-ins in order, run on the
//! microphone by whatever carries it (the PipeWire/PulseAudio stream on
//! Linux, the ASIO stream on Windows).
//!
//! The window changes the chain under the same lock the audio thread takes
//! for each block. The audio thread only tries it: while the window holds it
//! (adding, moving or re-activating plug-ins, which is rare and short), the
//! block passes unprocessed instead of waiting.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError};

use super::graph::{AudioBuffers, AudioProcessor, NoDenormals};

/// The longest block a plug-in gets; longer ones are processed in parts.
pub const MAX_BLOCK: usize = 1024;
/// The microphone is mono, and so is the chain: plug-ins that want stereo
/// get it doubled and give back their left channel.
pub const CHANNELS: usize = 1;
/// Consecutive blocks containing NaN/Inf before an insert is reset.
pub const NON_FINITE_RESET_BLOCKS: u32 = 4;
/// Maximum automatic resets before a persistently faulting insert is disabled.
pub const MAX_AUTO_RESETS: u8 = 3;
/// Clean blocks needed after an auto-reset to clear the reset counter.
const CLEAN_BLOCKS_TO_RECOVER: u32 = 50;

/// A plug-in in the chain.
pub struct Insert {
    /// Matches the window's slot.
    pub id: u64,
    pub processor: Box<dyn AudioProcessor>,
    pub bypassed: bool,
    /// Activated for the rack's rate; one that refused is skipped.
    pub active: bool,
    consecutive_non_finite: u32,
    clean_blocks: u32,
    auto_resets: u8,
}

impl Insert {
    pub fn new(id: u64, processor: Box<dyn AudioProcessor>, bypassed: bool, active: bool) -> Self {
        Self {
            id,
            processor,
            bypassed,
            active,
            consecutive_non_finite: 0,
            clean_blocks: 0,
            auto_resets: 0,
        }
    }

    pub fn reset_fault_state(&mut self) {
        self.consecutive_non_finite = 0;
        self.clean_blocks = 0;
        self.auto_resets = 0;
    }

    pub fn needs_reset(&self) -> bool {
        self.consecutive_non_finite >= NON_FINITE_RESET_BLOCKS
    }

    pub fn can_auto_reset(&self) -> bool {
        self.auto_resets < MAX_AUTO_RESETS
    }

    pub fn mark_auto_reset(&mut self) {
        self.auto_resets = self.auto_resets.saturating_add(1);
        self.consecutive_non_finite = 0;
        self.clean_blocks = 0;
    }
}

pub struct Rack {
    pub inserts: Vec<Insert>,
    /// The rate the inserts are activated for; 0 before the first time.
    pub rate: f64,
    buffers: Vec<Vec<f32>>,
}

static RACK: Mutex<Rack> = Mutex::new(Rack {
    inserts: Vec::new(),
    rate: 0.0,
    buffers: Vec::new(),
});
/// The master switch, read before anything else on each block.
static ENABLED: AtomicBool = AtomicBool::new(false);
/// Set on the audio thread when any insert produced non-finite samples.
static HAS_FAULT: AtomicBool = AtomicBool::new(false);

/// The rack for the window. Waits at most one block of the audio thread.
pub fn lock() -> MutexGuard<'static, Rack> {
    RACK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Returns true once after any insert produced NaN/Inf on the audio thread.
pub fn has_fault() -> bool {
    HAS_FAULT.swap(false, Ordering::AcqRel)
}

impl Rack {
    /// Activates every insert for `rate`; returns the ids that refused, with
    /// the reason.
    pub fn activate(&mut self, rate: f64) -> Vec<(u64, String)> {
        if self.buffers.is_empty() {
            self.buffers = vec![vec![0.0; MAX_BLOCK]; CHANNELS];
        }
        self.rate = rate;
        let mut failed = Vec::new();
        for insert in &mut self.inserts {
            insert.reset_fault_state();
            insert.processor.deactivate();
            match insert.processor.activate(rate, MAX_BLOCK, CHANNELS) {
                Ok(()) => insert.active = true,
                Err(error) => {
                    insert.active = false;
                    failed.push((insert.id, error));
                }
            }
        }
        failed
    }

    /// Makes room for blocks before the first activation, so a processor
    /// added later only needs its own.
    pub fn prepare(&mut self, rate: f64) {
        if self.buffers.is_empty() {
            self.buffers = vec![vec![0.0; MAX_BLOCK]; CHANNELS];
        }
        self.rate = rate;
    }

    fn working(&self) -> bool {
        !self.buffers.is_empty() && self.inserts.iter().any(|i| i.active && !i.bypassed)
    }

    /// Runs the chain over the first `frames` samples of the chain buffer.
    fn run_block(&mut self, frames: usize) {
        let Rack {
            inserts, buffers, ..
        } = self;
        for sample in &mut buffers[0][..frames] {
            if !sample.is_finite() {
                *sample = 0.0;
            }
        }
        let mut audio = AudioBuffers::new(buffers, frames);
        for insert in inserts.iter_mut().filter(|i| i.active && !i.bypassed) {
            insert.processor.process(&mut audio);
            // A filter gone wild gives NaN or infinity from then on: isolate
            // it immediately so downstream plug-ins do not latch onto NaN.
            let mut bad = false;
            for sample in audio.channel(0) {
                if !sample.is_finite() {
                    *sample = 0.0;
                    bad = true;
                }
            }
            if bad {
                insert.consecutive_non_finite = insert.consecutive_non_finite.saturating_add(1);
                insert.clean_blocks = 0;
                HAS_FAULT.store(true, Ordering::Release);
            } else {
                insert.consecutive_non_finite = 0;
                if insert.auto_resets > 0 {
                    insert.clean_blocks = insert.clean_blocks.saturating_add(1);
                    if insert.clean_blocks >= CLEAN_BLOCKS_TO_RECOVER {
                        insert.auto_resets = 0;
                        insert.clean_blocks = 0;
                    }
                }
            }
        }
    }
}

/// Takes the rack for one block of the audio thread, if it is to run at
/// `rate` and nobody else has it.
fn try_rack(rate: f64) -> Option<MutexGuard<'static, Rack>> {
    if !ENABLED.load(Ordering::Relaxed) {
        return None;
    }
    let rack = match RACK.try_lock() {
        Ok(rack) => rack,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(TryLockError::WouldBlock) => return None,
    };
    (rack.rate == rate && rack.working()).then_some(rack)
}

/// Runs the chain over `frames` samples read from `input` and written to
/// `output`, on the audio thread. Returns false, having touched nothing,
/// when the chain does not run: the caller passes the signal on itself.
#[cfg_attr(windows, allow(dead_code))]
pub fn process_with(
    frames: usize,
    rate: f64,
    input: impl Fn(usize) -> f32,
    mut output: impl FnMut(usize, f32),
) -> bool {
    let Some(mut rack) = try_rack(rate) else {
        return false;
    };
    let _flush = NoDenormals::new();
    let mut start = 0;
    while start < frames {
        let count = (frames - start).min(MAX_BLOCK);
        for (i, sample) in rack.buffers[0][..count].iter_mut().enumerate() {
            *sample = input(start + i);
        }
        rack.run_block(count);
        for (i, &sample) in rack.buffers[0][..count].iter().enumerate() {
            output(start + i, sample);
        }
        start += count;
    }
    true
}

/// [`process_with`] in place.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn process(samples: &mut [f32], rate: f64) -> bool {
    let Some(mut rack) = try_rack(rate) else {
        return false;
    };
    let _flush = NoDenormals::new();
    for chunk in samples.chunks_mut(MAX_BLOCK) {
        let count = chunk.len();
        rack.buffers[0][..count].copy_from_slice(chunk);
        rack.run_block(count);
        chunk.copy_from_slice(&rack.buffers[0][..count]);
    }
    true
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::fx::Result;

    /// Multiplies by a factor; the tests run it in place of a plug-in.
    pub struct Gain(pub f32);

    impl AudioProcessor for Gain {
        fn activate(&mut self, _: f64, _: usize, _: usize) -> Result<()> {
            Ok(())
        }

        fn process(&mut self, buffers: &mut AudioBuffers<'_>) {
            for channel in 0..buffers.channel_count() {
                for sample in buffers.channel(channel) {
                    *sample *= self.0;
                }
            }
        }
    }

    /// The rack is one per process: tests that use it take turns.
    pub static TURN: Mutex<()> = Mutex::new(());

    #[test]
    fn the_chain_runs_in_order_at_its_rate_only() {
        let _turn = TURN.lock().unwrap_or_else(|p| p.into_inner());
        {
            let mut rack = lock();
            rack.inserts = vec![
                Insert::new(1, Box::new(Gain(2.0)), false, false),
                Insert::new(2, Box::new(Gain(10.0)), true, false),
            ];
            assert!(rack.activate(48_000.0).is_empty());
        }
        set_enabled(true);

        // Longer than a block: processed in parts.
        let mut samples = vec![0.25; MAX_BLOCK + 3];
        assert!(process(&mut samples, 48_000.0));
        assert!(samples.iter().all(|&s| s == 0.5), "bypassed insert ran");

        let mut other = vec![0.25; 8];
        assert!(!process(&mut other, 44_100.0), "ran at another rate");
        assert_eq!(other, vec![0.25; 8]);

        let mut out = [0.0; 4];
        assert!(process_with(4, 48_000.0, |i| i as f32, |i, s| out[i] = s));
        assert_eq!(out, [0.0, 2.0, 4.0, 6.0]);

        set_enabled(false);
        let mut off = vec![0.25; 8];
        assert!(!process(&mut off, 48_000.0));
        lock().inserts.clear();
    }

    #[test]
    fn a_busy_rack_lets_the_block_through() {
        let _turn = TURN.lock().unwrap_or_else(|p| p.into_inner());
        {
            let mut rack = lock();
            rack.inserts = vec![Insert::new(1, Box::new(Gain(f32::NAN)), false, false)];
            rack.activate(48_000.0);
        }
        let _ = has_fault();
        set_enabled(true);
        let held = lock();
        let mut samples = vec![0.25; 8];
        assert!(!process(&mut samples, 48_000.0));
        drop(held);
        // NaN from a plug-in reaches nobody.
        assert!(process(&mut samples, 48_000.0));
        assert_eq!(samples, vec![0.0; 8]);
        assert!(has_fault());
        set_enabled(false);
        lock().inserts.clear();
    }

    struct LatchNaN(bool);

    impl AudioProcessor for LatchNaN {
        fn activate(&mut self, _: f64, _: usize, _: usize) -> Result<()> {
            self.0 = false;
            Ok(())
        }

        fn process(&mut self, buffers: &mut AudioBuffers<'_>) {
            for sample in buffers.channel(0) {
                if !sample.is_finite() {
                    self.0 = true;
                }
                if self.0 {
                    *sample = f32::NAN;
                } else {
                    *sample *= 2.0;
                }
            }
        }
    }

    struct EmitNaNOnce(bool);

    impl AudioProcessor for EmitNaNOnce {
        fn activate(&mut self, _: f64, _: usize, _: usize) -> Result<()> {
            self.0 = true;
            Ok(())
        }

        fn process(&mut self, buffers: &mut AudioBuffers<'_>) {
            if self.0 {
                self.0 = false;
                buffers.channel(0)[0] = f32::NAN;
            }
        }
    }

    #[test]
    fn non_finite_output_is_isolated_before_downstream_inserts() {
        let _turn = TURN.lock().unwrap_or_else(|p| p.into_inner());
        let _ = has_fault();
        {
            let mut rack = lock();
            rack.inserts = vec![
                Insert::new(1, Box::new(EmitNaNOnce(true)), false, false),
                Insert::new(2, Box::new(LatchNaN(false)), false, false),
            ];
            assert!(rack.activate(48_000.0).is_empty());
        }
        set_enabled(true);

        let mut first = vec![0.25; 8];
        assert!(process(&mut first, 48_000.0));
        assert!(has_fault());
        assert_eq!(first[0], 0.0);
        assert_eq!(&first[1..], &[0.5; 7]);

        let mut second = vec![0.25; 8];
        assert!(process(&mut second, 48_000.0));
        assert!(!has_fault());
        assert_eq!(second, vec![0.5; 8]);

        set_enabled(false);
        lock().inserts.clear();
    }

    #[test]
    fn repeated_non_finite_output_flags_insert_for_reset() {
        let _turn = TURN.lock().unwrap_or_else(|p| p.into_inner());
        let _ = has_fault();
        {
            let mut rack = lock();
            rack.inserts = vec![Insert::new(1, Box::new(Gain(f32::INFINITY)), false, false)];
            assert!(rack.activate(48_000.0).is_empty());
        }
        set_enabled(true);

        for _ in 0..NON_FINITE_RESET_BLOCKS {
            let mut samples = vec![0.25; 8];
            assert!(process(&mut samples, 48_000.0));
            assert_eq!(samples, vec![0.0; 8]);
        }
        assert!(has_fault());
        {
            let mut rack = lock();
            let insert = &mut rack.inserts[0];
            assert!(insert.needs_reset());
            assert!(insert.can_auto_reset());
            insert.mark_auto_reset();
            assert!(!insert.needs_reset());
            insert.processor = Box::new(Gain(1.0));
        }

        for _ in 0..CLEAN_BLOCKS_TO_RECOVER {
            let mut samples = vec![0.25; 8];
            assert!(process(&mut samples, 48_000.0));
            assert_eq!(samples, vec![0.25; 8]);
        }
        assert!(!has_fault());
        {
            let rack = lock();
            assert_eq!(rack.inserts[0].auto_resets, 0);
        }

        set_enabled(false);
        lock().inserts.clear();
    }
}
