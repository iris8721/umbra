//! Calls into the C API for the integration tests that drive it as a C host
//! would. Tests reach the API only through `api!` and `tostring`, passing a
//! state from `umbra_newstate` that is still open (or the one a registered
//! function receives) and C strings that outlive the call, as every API
//! function requires.

/// Calls the C API function `f` with the given arguments.
macro_rules! api {
    ($f:ident($($arg:expr),* $(,)?)) => {
        // SAFETY: callers pass a live state and live C strings (module docs).
        unsafe { ::umbra::api::$f($($arg),*) }
    };
}

/// The string at `idx`, read through `umbra_tostring` the way a C host would.
#[expect(non_snake_case, reason = "`U` is the C API's state pointer name")]
pub fn tostring(U: *mut umbra::api::UmbraState, idx: std::ffi::c_int) -> String {
    let p = api!(umbra_tostring(U, idx));
    assert!(!p.is_null(), "the value at {idx} is not a string");
    // SAFETY: a non-null umbra_tostring result is NUL-terminated and stays
    // valid while the value is on the stack.
    unsafe { std::ffi::CStr::from_ptr(p) }.to_str().unwrap().to_owned()
}
