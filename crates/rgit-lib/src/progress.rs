// SPDX-License-Identifier: MIT
//! The receiver of progress text and messages (ADR 0005, "Callbacks and
//! tokens").

/// A shared handle to a [`Messages`](crate::Messages) receiver: where
/// [`Meters`](crate::Meters) draw their progress lines and where
/// operations send the `error:`, `warning:` and `hint:` lines `git`
/// would print. Cheap to clone; [`Sink::discard`] (the default) drops
/// everything at no cost.
///
/// The progress text arrives as [`MessageLevel::Partial`](crate::MessageLevel)
/// pieces: the `\r` that redraws a line and the final line feed are part
/// of the text, so writing the pieces one after another to a terminal
/// shows what `git` shows.
///
/// ```
/// use std::sync::{Arc, Mutex};
/// use rgit::{MessageLevel, Messages, Meters, Sink};
///
/// /// Keeps the last line of each meter.
/// #[derive(Default)]
/// struct Lines(Mutex<String>);
///
/// impl Messages for Lines {
///     fn message(&self, level: MessageLevel, text: &str) {
///         if level == MessageLevel::Partial {
///             self.0.lock().unwrap().push_str(text);
///         }
///     }
/// }
///
/// let lines = Arc::new(Lines::default());
/// let meters = Meters::new(Sink::new(lines.clone()), 80);
/// assert!(meters.is_shown());
/// assert!(!Meters::new(Sink::discard(), 80).is_shown());
/// // Hand `meters` to the options of a fetch, clone or maintenance run
/// // (`FetchOptions::meters`, ...).
/// # let _ = meters;
/// ```
pub use rgit_progress::callback::Sink;
