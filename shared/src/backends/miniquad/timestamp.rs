extern "C" {
    pub fn naia_now() -> f64;
}

#[doc(hidden)]
pub struct Timestamp;

impl Timestamp {
    /// Returns the current monotonic time as milliseconds since the JS
    /// time origin (`performance.now()`), NOT the Unix epoch. Consumers
    /// must treat the value as opaque (the handshake timestamp echo does:
    /// equality/HMAC only, no freshness or epoch comparison).
    #[expect(unsafe_code, reason = "miniquad JS bridge FFI call")]
    pub fn now() -> u64 {
        // SAFETY: naia_now() is an extern "C" function provided by the miniquad JavaScript
        // runtime. It returns the current time in milliseconds as a double with no side-effects
        // and no preconditions. wasm32 is single-threaded so there are no data races.
        unsafe { naia_now() as u64 }
    }
}
