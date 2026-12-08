//! The ASIO stream on Windows, run on the window's thread like the driver's
//! COM object wants.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use super::{Output, Status};
use crate::fx::asio::{self, Stream};

/// Pauses before trying again after the stream failed to start (booting up,
/// or another program holds the driver).
const RETRIES: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];

fn retry_delay(failures: usize) -> Duration {
    RETRIES[failures.min(RETRIES.len() - 1)]
}

#[derive(Default)]
struct State {
    wanted: Option<String>,
    stream: Option<Stream>,
    outputs: Vec<Output>,
    problem: Option<String>,
    retry: Option<Instant>,
    failures: usize,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn list(outputs: &[(usize, String)]) -> Vec<Output> {
    outputs
        .iter()
        .map(|(first, name)| Output {
            id: first.to_string(),
            name: name.clone(),
        })
        .collect()
}

impl State {
    fn set(&mut self, output: Option<&str>) {
        if self.wanted.as_deref() != output {
            self.wanted = output.map(str::to_owned);
            self.stream = None;
            self.retry = None;
            self.failures = 0;
            if self.wanted.is_none() {
                self.problem = None;
            }
        }
        self.apply();
    }

    fn apply(&mut self) {
        let Some(wanted) = self.wanted.clone() else {
            self.stream = None;
            return;
        };
        if self.stream.is_some() || self.retry.is_some_and(|at| Instant::now() < at) {
            return;
        }
        let first = wanted.parse().unwrap_or(0);
        match Stream::start(first) {
            Ok(stream) => {
                self.outputs = list(stream.outputs());
                self.stream = Some(stream);
                self.problem = None;
                self.retry = None;
                self.failures = 0;
            }
            Err(error) => {
                self.problem = Some(error);
                self.retry = Some(Instant::now() + retry_delay(self.failures));
                self.failures = self.failures.saturating_add(1);
            }
        }
    }
}

pub fn set(output: Option<&str>) {
    STATE.with_borrow_mut(|state| state.set(output));
}

/// Starts the stream again when the driver asks for it or after a failure.
pub fn tick() {
    STATE.with_borrow_mut(|state| {
        if state.stream.as_ref().is_some_and(Stream::needs_restart) {
            state.stream = None;
            state.retry = None;
            state.failures = 0;
        }
        state.apply();
    });
}

/// Reads the driver's outputs again; while the stream runs, the driver is
/// ours and its outputs came from starting it.
pub fn refresh() {
    STATE.with_borrow_mut(|state| {
        if let Some(stream) = &state.stream {
            state.outputs = list(stream.outputs());
            return;
        }
        match asio::outputs() {
            Ok(outputs) => {
                state.outputs = list(&outputs);
                if state.wanted.is_none() {
                    state.problem = None;
                }
            }
            Err(error) => state.problem = Some(error),
        }
    });
}

pub fn outputs() -> Vec<Output> {
    STATE.with_borrow(|state| state.outputs.clone())
}

pub fn status() -> Status {
    STATE.with_borrow(|state| Status {
        rate: state.stream.as_ref().map(Stream::rate),
        problem: state.problem.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_output_pairs() {
        let pairs = [
            (0, "Out 1 / Out 2".to_owned()),
            (2, "Out 3 / Out 4".to_owned()),
        ];
        assert_eq!(
            list(&pairs),
            vec![
                Output {
                    id: "0".to_owned(),
                    name: "Out 1 / Out 2".to_owned(),
                },
                Output {
                    id: "2".to_owned(),
                    name: "Out 3 / Out 4".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn clearing_wanted_clears_problem_while_noop_preserves_it() {
        let mut state = State {
            problem: Some("busy".to_owned()),
            ..State::default()
        };
        state.set(None);
        assert_eq!(state.problem.as_deref(), Some("busy"));

        state.wanted = Some("0".to_owned());
        state.set(None);
        assert_eq!(state.problem, None);
    }

    #[test]
    fn retry_delays_step_up_to_cap() {
        let got: Vec<Duration> = (0..=4).map(retry_delay).collect();
        assert_eq!(
            got,
            [
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(5),
                Duration::from_secs(10),
                Duration::from_secs(10),
            ]
        );
    }
}
