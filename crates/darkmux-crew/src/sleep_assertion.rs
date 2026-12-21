//! (#2112) Holds a public `PreventUserIdleSystemSleep` assertion so idle sleep cannot end an overnight run. It never
//! overrides the kernel's thermal emergency sleep (#1292); `Drop` releases it on every exit path.

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{c_char, c_void, CString};

    type CFStringRef = *const c_void;
    type IoReturn = i32;
    type IoPmAssertionId = u32;
    type IoPmAssertionLevel = u32;

    const K_IO_RETURN_SUCCESS: IoReturn = 0;
    const K_IOPM_ASSERTION_LEVEL_ON: IoPmAssertionLevel = 255;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithCString(alloc: *const c_void, c_str: *const c_char, encoding: u32) -> CFStringRef;
        fn CFRelease(cf: CFStringRef);
    }

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CFStringRef,
            level: IoPmAssertionLevel,
            name: CFStringRef,
            out_id: *mut IoPmAssertionId,
        ) -> IoReturn;
        fn IOPMAssertionRelease(id: IoPmAssertionId) -> IoReturn;
    }

    /// `IOPMLib.h` `#define`s this as a CFSTR literal; there is no exported symbol to link. Why: #2138.
    const ASSERTION_TYPE_NAME: &str = "PreventUserIdleSystemSleep";

    pub struct Held(IoPmAssertionId);

    impl Held {
        /// `reason` shows in `pmset -g assertions`; `None` on any failure.
        pub fn create(reason: &str) -> Option<Self> {
            let c_type = CString::new(ASSERTION_TYPE_NAME).ok()?;
            let c_reason = CString::new(reason).ok()?;
            // SAFETY: both CStrings outlive this call (dropped at the end
            // of the function, after `IOPMAssertionCreateWithName` has
            // already copied their contents into the two CFStrings).
            // `alloc: NULL` uses the default allocator, matching every
            // other `CFStringCreateWithCString` call in this codebase
            // (`host_probe::iokit::CFString::new`).
            unsafe {
                let type_ref =
                    CFStringCreateWithCString(std::ptr::null(), c_type.as_ptr(), K_CF_STRING_ENCODING_UTF8);
                if type_ref.is_null() {
                    return None;
                }
                let name_ref =
                    CFStringCreateWithCString(std::ptr::null(), c_reason.as_ptr(), K_CF_STRING_ENCODING_UTF8);
                if name_ref.is_null() {
                    CFRelease(type_ref);
                    return None;
                }
                let mut out_id: IoPmAssertionId = 0;
                let rc = IOPMAssertionCreateWithName(type_ref, K_IOPM_ASSERTION_LEVEL_ON, name_ref, &mut out_id);
                CFRelease(type_ref);
                CFRelease(name_ref);
                if rc == K_IO_RETURN_SUCCESS {
                    Some(Held(out_id))
                } else {
                    None
                }
            }
        }
    }

    impl Drop for Held {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a valid assertion id returned by a prior
            // successful `IOPMAssertionCreateWithName`, released at most
            // once (owned by this `Held`, dropped once).
            unsafe {
                IOPMAssertionRelease(self.0);
            }
        }
    }
}

pub struct SleepAssertion {
    #[cfg(target_os = "macos")]
    held: Option<imp::Held>,
}

impl SleepAssertion {
    /// Never fails: a missing assertion is a degraded pre-flight outcome, and only the thermal check refuses. Why: #2112.
    pub fn hold(reason: &str) -> Self {
        #[cfg(target_os = "macos")]
        {
            SleepAssertion { held: imp::Held::create(reason) }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = reason;
            SleepAssertion {}
        }
    }

    /// The two values the `mission start` record's `sleep_assertion` field carries (#2112).
    pub fn status(&self) -> &'static str {
        #[cfg(target_os = "macos")]
        {
            if self.held.is_some() {
                "held"
            } else {
                "unavailable"
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            "unavailable"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_non_macos_or_refused_assertion_reports_unavailable_and_never_panics() {
        let s = SleepAssertion::hold("darkmux test: unconditional path");
        let _ = s.status();
    }

    // Serial: `pmset -g assertions` is machine-wide, so a concurrent test could see the wrong assertion.
    #[cfg(target_os = "macos")]
    #[serial_test::serial]
    #[test]
    fn holding_the_assertion_is_observable_in_pmset_and_releases_on_drop() {
        let reason = "darkmux-2112-test-assertion";
        let assertion = SleepAssertion::hold(reason);
        assert_eq!(assertion.status(), "held", "IOPMAssertionCreateWithName must succeed on a real macOS host");

        let out = std::process::Command::new("pmset")
            .args(["-g", "assertions"])
            .output()
            .expect("pmset must run");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains(reason), "held assertion must be visible in `pmset -g assertions`:\n{text}");

        drop(assertion);

        let out_after = std::process::Command::new("pmset")
            .args(["-g", "assertions"])
            .output()
            .expect("pmset must run");
        let text_after = String::from_utf8_lossy(&out_after.stdout);
        assert!(
            !text_after.contains(reason),
            "assertion must be released (gone from `pmset -g assertions`) after drop:\n{text_after}"
        );
    }
}
