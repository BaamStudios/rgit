// SPDX-License-Identifier: MIT
//! A small safe wrapper around the PCRE2 library (`pcre2-sys`, which
//! bundles the PCRE2 sources, BSD-3-Clause), for `git grep -P`.
//!
//! git itself matches `-P` patterns with PCRE2, so the wrapper exposes
//! exactly what a grep needs: compile a pattern with a handful of
//! options, find the leftmost match in a subject from a start offset
//! (JIT compiled when the platform has a JIT), and PCRE2's own error
//! messages for patterns and for matches that fail (match limit, JIT
//! stack limit, ...).

use std::cell::RefCell;
use std::ptr::{self, NonNull};
use std::sync::Arc;

use pcre2_sys as sys;

/// Compile-time options.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// `-i`.
    pub caseless: bool,
    /// Match UTF-8 characters instead of bytes (`PCRE2_UTF`).
    pub utf: bool,
    /// Unicode properties for `\w`, `\d`, `[[:alpha:]]` and case folding
    /// (`PCRE2_UCP`; only with `utf`).
    pub ucp: bool,
    /// `^` and `$` match at line starts and ends (`PCRE2_MULTILINE`).
    pub multiline: bool,
    /// Compile without the JIT even if there is one.
    pub no_jit: bool,
}

/// A pattern that does not compile: the message of PCRE2 and the offset
/// of the error in the pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileError {
    /// The message, e.g. `missing closing parenthesis`.
    pub message: String,
    /// Byte offset in the pattern.
    pub offset: usize,
    /// The JIT could not compile the pattern (`message` is empty): the
    /// PCRE2 error code.
    pub jit_error: Option<i32>,
}

/// A match that failed: the PCRE2 error code and its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchError {
    /// The (negative) PCRE2 error code.
    pub code: i32,
    /// The message, e.g. `JIT stack limit reached`.
    pub message: String,
    /// The JIT matcher failed (not the interpreter).
    pub jit: bool,
}

fn message(code: i32) -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for 256 bytes and PCRE2 writes at most
    // that many, NUL terminated.
    let n = unsafe { sys::pcre2_get_error_message_8(code, buf.as_mut_ptr(), buf.len()) };
    if n < 0 {
        return format!("error {code}");
    }
    String::from_utf8_lossy(&buf[..n as usize]).into_owned()
}

struct Code {
    ptr: NonNull<sys::pcre2_code_8>,
    jit: bool,
}

// SAFETY: a compiled PCRE2 pattern is immutable and may be matched from
// several threads at once (each with its own match data).
unsafe impl Send for Code {}
// SAFETY: see above.
unsafe impl Sync for Code {}

impl Drop for Code {
    fn drop(&mut self) {
        // SAFETY: `ptr` came from `pcre2_compile_8` and is freed once.
        unsafe { sys::pcre2_code_free_8(self.ptr.as_ptr()) }
    }
}

/// Compile `ptr` with the JIT; whether there is JIT code afterwards (a
/// pattern with `(*NO_JIT)` compiles to nothing, and so does a platform
/// without a JIT). Err: the pattern is one the JIT rejects (`\C` in UTF
/// mode, ...), with PCRE2's code.
///
/// # Safety
/// `ptr` is a valid compiled pattern.
unsafe fn jit_compile(ptr: NonNull<sys::pcre2_code_8>) -> Result<bool, i32> {
    // SAFETY: by the contract of this function.
    unsafe {
        let rc = sys::pcre2_jit_compile_8(ptr.as_ptr(), sys::PCRE2_JIT_COMPLETE);
        if rc == sys::PCRE2_ERROR_JIT_BADOPTION {
            // No JIT on this platform: the interpreter does it.
            return Ok(false);
        }
        if rc != 0 {
            return Err(rc);
        }
        let mut size = 0usize;
        let rc = sys::pcre2_pattern_info_8(
            ptr.as_ptr(),
            sys::PCRE2_INFO_JITSIZE,
            (&raw mut size).cast(),
        );
        Ok(rc == 0 && size > 0)
    }
}

struct Scratch {
    data: NonNull<sys::pcre2_match_data_8>,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // SAFETY: the match data is owned by this value and freed once.
        unsafe { sys::pcre2_match_data_free_8(self.data.as_ptr()) }
    }
}

/// A compiled pattern with the scratch space of one thread (`Clone` gives
/// another thread its own).
pub struct Regex {
    code: Arc<Code>,
    scratch: RefCell<Scratch>,
}

// SAFETY: the scratch space is owned by the value and only used through
// `&self` on one thread at a time (`RefCell`, not `Sync`).
unsafe impl Send for Regex {}

impl Clone for Regex {
    fn clone(&self) -> Regex {
        Regex {
            code: Arc::clone(&self.code),
            scratch: RefCell::new(new_scratch(&self.code)),
        }
    }
}

fn new_scratch(code: &Code) -> Scratch {
    // SAFETY: `code.ptr` is a valid compiled pattern; the null general
    // context selects the default allocator.
    let data =
        unsafe { sys::pcre2_match_data_create_from_pattern_8(code.ptr.as_ptr(), ptr::null_mut()) };
    let data = NonNull::new(data).expect("out of memory");
    Scratch { data }
}

impl Regex {
    /// Compile `pattern`.
    pub fn new(pattern: &[u8], opts: Options) -> Result<Regex, CompileError> {
        let mut flags = 0u32;
        if opts.caseless {
            flags |= sys::PCRE2_CASELESS;
        }
        if opts.multiline {
            flags |= sys::PCRE2_MULTILINE;
        }
        if opts.utf {
            flags |= sys::PCRE2_UTF | sys::PCRE2_MATCH_INVALID_UTF;
            if opts.ucp {
                flags |= sys::PCRE2_UCP;
            }
        }
        let mut code = 0i32;
        let mut offset = 0usize;
        // SAFETY: the pattern pointer and length describe `pattern`;
        // `code` and `offset` are valid out parameters.
        let p = unsafe {
            sys::pcre2_compile_8(
                pattern.as_ptr(),
                pattern.len(),
                flags,
                &mut code,
                &mut offset,
                ptr::null_mut(),
            )
        };
        let Some(ptr) = NonNull::new(p) else {
            return Err(CompileError {
                message: message(code),
                offset,
                jit_error: None,
            });
        };
        // SAFETY: `ptr` is a freshly compiled pattern.
        let jit = if opts.no_jit {
            false
        } else {
            // SAFETY: `ptr` is a valid compiled pattern.
            match unsafe { jit_compile(ptr) } {
                Ok(jit) => jit,
                Err(code) => {
                    // SAFETY: freed once, not used afterwards.
                    unsafe { sys::pcre2_code_free_8(ptr.as_ptr()) };
                    return Err(CompileError {
                        message: String::new(),
                        offset: 0,
                        jit_error: Some(code),
                    });
                }
            }
        };
        let code = Arc::new(Code { ptr, jit });
        let scratch = RefCell::new(new_scratch(&code));
        Ok(Regex { code, scratch })
    }

    /// The leftmost match in `subject` starting at or after `start`;
    /// look-behind sees the text before `start`. `not_bol`: `start` is not
    /// the start of a line for `^` (without multi-line).
    pub fn find_at(
        &self,
        subject: &[u8],
        start: usize,
        not_bol: bool,
    ) -> Result<Option<(usize, usize)>, MatchError> {
        let jit = self.code.jit;
        let sc = self.scratch.borrow();
        let opts = if not_bol { sys::PCRE2_NOTBOL } else { 0 };
        // SAFETY: the subject, the pattern and the match data are valid
        // for the call; `start <= subject.len()` is checked by PCRE2.
        let rc = unsafe {
            if jit {
                sys::pcre2_jit_match_8(
                    self.code.ptr.as_ptr(),
                    subject.as_ptr(),
                    subject.len(),
                    start,
                    opts,
                    sc.data.as_ptr(),
                    ptr::null_mut(),
                )
            } else {
                sys::pcre2_match_8(
                    self.code.ptr.as_ptr(),
                    subject.as_ptr(),
                    subject.len(),
                    start,
                    opts,
                    sc.data.as_ptr(),
                    ptr::null_mut(),
                )
            }
        };
        if rc == sys::PCRE2_ERROR_NOMATCH {
            return Ok(None);
        }
        if rc < 0 {
            return Err(MatchError {
                code: rc,
                message: message(rc),
                jit,
            });
        }
        // SAFETY: after a successful match the vector holds at least the
        // pair for the whole match.
        let (s, e) = unsafe {
            let v = sys::pcre2_get_ovector_pointer_8(sc.data.as_ptr());
            (*v, *v.add(1))
        };
        Ok(Some((s, e)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(p: &str, s: &str, o: Options) -> Option<(usize, usize)> {
        Regex::new(p.as_bytes(), o)
            .unwrap()
            .find_at(s.as_bytes(), 0, false)
            .unwrap()
    }

    #[test]
    fn backreference_and_lookaround() {
        let o = Options::default();
        assert_eq!(find(r"(\w)\1", "abccd", o), Some((2, 4)));
        assert_eq!(find(r"(?<=a)b", "xab", o), Some((2, 3)));
        assert_eq!(find(r"foo\Kbar", "foobar", o), Some((3, 6)));
        assert_eq!(find(r"a++a", "aaa", o), None);
    }

    #[test]
    fn utf_and_errors() {
        let o = Options {
            utf: true,
            ucp: true,
            ..Options::default()
        };
        assert_eq!(find(r"\w+", "\u{e9}t\u{e9}", o), Some((0, 5)));
        let e = Regex::new(b"(", Options::default()).err().unwrap();
        assert_eq!(e.message, "missing closing parenthesis");
    }

    #[test]
    fn clones_match_independently() {
        let r = Regex::new(b"b+", Options::default()).unwrap();
        let r2 = r.clone();
        assert_eq!(r.find_at(b"abbb", 0, false), Ok(Some((1, 4))));
        assert_eq!(r2.find_at(b"abbb", 2, false), Ok(Some((2, 4))));
    }
}
