//! Apple `Security/AuthorizationPlugin.h` C ABI implementation for L3 `AnyCuLockGuardian`.
//! Guarantees `<10ms` zero-block passthrough to native Touch ID / password unlock whenever no active lease exists.

use std::ffi::{CStr, c_char, c_void};
use std::path::Path;

use crate::lease::{default_lease_path, now_unix_secs, read_lease_from};

pub type AuthorizationEngineRef = *mut c_void;
pub type AuthorizationPluginRef = *mut c_void;
pub type AuthorizationMechanismRef = *mut c_void;
pub type AuthorizationSessionId = *mut c_void;
pub type AuthorizationString = *const c_char;
pub type AuthorizationMechanismId = *const c_char;

pub const K_AUTHORIZATION_PLUGIN_INTERFACE_VERSION: u32 = 0;
pub const K_AUTHORIZATION_CALLBACKS_VERSION: u32 = 4;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorizationResult {
    Allow = 0,
    Deny = 1,
    Undefined = 2,
    UserCanceled = 3,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AuthorizationValue {
    pub length: usize,
    pub data: *mut c_void,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AuthorizationValueVector {
    pub count: u32,
    pub values: *mut AuthorizationValue,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AuthorizationCallbacks {
    pub version: u32,
    pub set_result: Option<unsafe extern "C" fn(AuthorizationEngineRef, AuthorizationResult) -> i32>,
    pub request_interrupt: Option<unsafe extern "C" fn(AuthorizationEngineRef) -> i32>,
    pub did_deactivate: Option<unsafe extern "C" fn(AuthorizationEngineRef) -> i32>,
    pub get_context_value: Option<
        unsafe extern "C" fn(
            AuthorizationEngineRef,
            AuthorizationString,
            *mut u32,
            *mut *const AuthorizationValue,
        ) -> i32,
    >,
    pub set_context_value: Option<
        unsafe extern "C" fn(
            AuthorizationEngineRef,
            AuthorizationString,
            u32,
            *const AuthorizationValue,
        ) -> i32,
    >,
    pub get_hint_value: Option<
        unsafe extern "C" fn(
            AuthorizationEngineRef,
            AuthorizationString,
            *mut *const AuthorizationValue,
        ) -> i32,
    >,
    pub set_hint_value: Option<
        unsafe extern "C" fn(
            AuthorizationEngineRef,
            AuthorizationString,
            *const AuthorizationValue,
        ) -> i32,
    >,
    pub get_arguments: Option<
        unsafe extern "C" fn(
            AuthorizationEngineRef,
            *mut *const AuthorizationValueVector,
        ) -> i32,
    >,
    pub get_session_id:
        Option<unsafe extern "C" fn(AuthorizationEngineRef, *mut AuthorizationSessionId) -> i32>,
    pub get_immutable_hint_value: Option<
        unsafe extern "C" fn(
            AuthorizationEngineRef,
            AuthorizationString,
            *mut *const AuthorizationValue,
        ) -> i32,
    >,
    pub get_la_context:
        Option<unsafe extern "C" fn(AuthorizationEngineRef, *mut *const c_void) -> i32>,
    pub get_token_identities: Option<
        unsafe extern "C" fn(AuthorizationEngineRef, *const c_void, *mut *const c_void) -> i32,
    >,
    pub get_tk_token_watcher:
        Option<unsafe extern "C" fn(AuthorizationEngineRef, *mut *const c_void) -> i32>,
    pub remove_hint_value:
        Option<unsafe extern "C" fn(AuthorizationEngineRef, AuthorizationString) -> i32>,
    pub remove_context_value:
        Option<unsafe extern "C" fn(AuthorizationEngineRef, AuthorizationString) -> i32>,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AuthorizationPluginInterface {
    pub version: u32,
    pub plugin_destroy: Option<unsafe extern "C" fn(AuthorizationPluginRef) -> i32>,
    pub mechanism_create: Option<
        unsafe extern "C" fn(
            AuthorizationPluginRef,
            AuthorizationEngineRef,
            AuthorizationMechanismId,
            *mut AuthorizationMechanismRef,
        ) -> i32,
    >,
    pub mechanism_invoke: Option<unsafe extern "C" fn(AuthorizationMechanismRef) -> i32>,
    pub mechanism_deactivate: Option<unsafe extern "C" fn(AuthorizationMechanismRef) -> i32>,
    pub mechanism_destroy: Option<unsafe extern "C" fn(AuthorizationMechanismRef) -> i32>,
}

struct PluginState {
    callbacks: *const AuthorizationCallbacks,
}

struct MechanismState {
    engine: AuthorizationEngineRef,
    callbacks: *const AuthorizationCallbacks,
    mechanism_id: String,
}

const ERR_SUCCESS: i32 = 0;
const ERR_INTERNAL: i32 = -60008; // errAuthorizationInternal
const MAX_CALLBACKS_VERSION: u32 = 16;

fn callbacks_version_valid(cb: &AuthorizationCallbacks) -> bool {
    cb.version <= MAX_CALLBACKS_VERSION
}

fn catch_abi(f: impl FnOnce() -> i32) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(ERR_INTERNAL)
}

static PLUGIN_INTERFACE: AuthorizationPluginInterface = AuthorizationPluginInterface {
    version: K_AUTHORIZATION_PLUGIN_INTERFACE_VERSION,
    plugin_destroy: Some(plugin_destroy),
    mechanism_create: Some(mechanism_create),
    mechanism_invoke: Some(mechanism_invoke),
    mechanism_deactivate: Some(mechanism_deactivate),
    mechanism_destroy: Some(mechanism_destroy),
};

/// Fast-path invocation checking a lease file: takes <1ms when no active lease is present
/// so native macOS Touch ID / password unlock never stalls.
///
/// # Safety
/// `engine` and `callbacks` must be valid pointers passed by macOS SecurityAgent for an active mechanism.
pub unsafe fn mechanism_invoke_with_lease_path(
    engine: AuthorizationEngineRef,
    callbacks: *const AuthorizationCallbacks,
    lease_path: &Path,
) -> i32 {
    if engine.is_null() || callbacks.is_null() {
        return ERR_INTERNAL;
    }
    // SAFETY: Caller supplies valid `AuthorizationCallbacks` pointer from `AuthorizationPluginCreate`.
    let cb = unsafe { &*callbacks };
    if !callbacks_version_valid(cb) {
        return ERR_INTERNAL;
    }
    let Some(set_result) = cb.set_result else {
        return ERR_INTERNAL;
    };

    if let Some(lease) = read_lease_from(lease_path)
        && lease.is_valid_at(now_unix_secs())
        && let Some(set_hint) = cb.set_hint_value
    {
        let mut flag = b"1\0".to_vec();
        let val = AuthorizationValue {
            length: 1,
            data: flag.as_mut_ptr().cast(),
        };
        let key = b"anycu.guardian.active\0";
        unsafe {
            let _ = set_hint(engine, key.as_ptr().cast(), &val);
        }
    }

    // Immediate non-blocking passthrough (`<10ms`) to preserve native unlock responsiveness.
    unsafe { set_result(engine, AuthorizationResult::Allow) }
}

unsafe extern "C" fn plugin_destroy(in_plugin: AuthorizationPluginRef) -> i32 {
    catch_abi(|| {
        if !in_plugin.is_null() {
            drop(unsafe { Box::from_raw(in_plugin.cast::<PluginState>()) });
        }
        ERR_SUCCESS
    })
}

unsafe extern "C" fn mechanism_create(
    in_plugin: AuthorizationPluginRef,
    in_engine: AuthorizationEngineRef,
    mechanism_id: AuthorizationMechanismId,
    out_mechanism: *mut AuthorizationMechanismRef,
) -> i32 {
    catch_abi(|| {
        if in_plugin.is_null() || in_engine.is_null() || out_mechanism.is_null() {
            return ERR_INTERNAL;
        }
        let plugin = unsafe { &*in_plugin.cast::<PluginState>() };
        if plugin.callbacks.is_null() {
            return ERR_INTERNAL;
        }
        let cb = unsafe { &*plugin.callbacks };
        if !callbacks_version_valid(cb) {
            return ERR_INTERNAL;
        }
        let mech_str = if mechanism_id.is_null() {
            "guardian".to_string()
        } else {
            unsafe { CStr::from_ptr(mechanism_id) }
                .to_string_lossy()
                .into_owned()
        };
        let mech = Box::new(MechanismState {
            engine: in_engine,
            callbacks: plugin.callbacks,
            mechanism_id: mech_str,
        });
        unsafe {
            *out_mechanism = Box::into_raw(mech).cast();
        }
        ERR_SUCCESS
    })
}

unsafe extern "C" fn mechanism_invoke(in_mechanism: AuthorizationMechanismRef) -> i32 {
    catch_abi(|| {
        if in_mechanism.is_null() {
            return ERR_INTERNAL;
        }
        let mech = unsafe { &*in_mechanism.cast::<MechanismState>() };
        let _ = &mech.mechanism_id;
        let lease_path = default_lease_path();
        unsafe { mechanism_invoke_with_lease_path(mech.engine, mech.callbacks, &lease_path) }
    })
}

unsafe extern "C" fn mechanism_deactivate(in_mechanism: AuthorizationMechanismRef) -> i32 {
    catch_abi(|| {
        if in_mechanism.is_null() {
            return ERR_INTERNAL;
        }
        let mech = unsafe { &*in_mechanism.cast::<MechanismState>() };
        if mech.engine.is_null() || mech.callbacks.is_null() {
            return ERR_INTERNAL;
        }
        let cb = unsafe { &*mech.callbacks };
        if !callbacks_version_valid(cb) {
            return ERR_INTERNAL;
        }
        if let Some(did_deact) = cb.did_deactivate {
            unsafe { did_deact(mech.engine) }
        } else {
            ERR_SUCCESS
        }
    })
}

unsafe extern "C" fn mechanism_destroy(in_mechanism: AuthorizationMechanismRef) -> i32 {
    catch_abi(|| {
        if !in_mechanism.is_null() {
            drop(unsafe { Box::from_raw(in_mechanism.cast::<MechanismState>()) });
        }
        ERR_SUCCESS
    })
}

/// Official Apple SecurityAgent entry point exported by `AnyCuLockGuardian.bundle`.
///
/// # Safety
/// `callbacks`, `out_plugin`, and `out_plugin_interface` must be valid non-null pointers from SecurityAgent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn AuthorizationPluginCreate(
    callbacks: *const AuthorizationCallbacks,
    out_plugin: *mut AuthorizationPluginRef,
    out_plugin_interface: *mut *const AuthorizationPluginInterface,
) -> i32 {
    catch_abi(|| {
        if callbacks.is_null() || out_plugin.is_null() || out_plugin_interface.is_null() {
            return ERR_INTERNAL;
        }
        let cb = unsafe { &*callbacks };
        if !callbacks_version_valid(cb) {
            return ERR_INTERNAL;
        }
        let plugin = Box::new(PluginState { callbacks });
        unsafe {
            *out_plugin = Box::into_raw(plugin).cast();
            *out_plugin_interface = &PLUGIN_INTERFACE as *const AuthorizationPluginInterface;
        }
        ERR_SUCCESS
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::time::Instant;

    use super::*;

    static LAST_RESULT: AtomicU32 = AtomicU32::new(99);
    static DEACTIVATED: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" fn mock_set_result(
        _engine: AuthorizationEngineRef,
        res: AuthorizationResult,
    ) -> i32 {
        LAST_RESULT.store(res as u32, Ordering::SeqCst);
        ERR_SUCCESS
    }

    unsafe extern "C" fn mock_did_deactivate(_engine: AuthorizationEngineRef) -> i32 {
        DEACTIVATED.store(true, Ordering::SeqCst);
        ERR_SUCCESS
    }

    #[test]
    fn authorization_plugin_create_and_fast_path_completes_under_10ms() {
        LAST_RESULT.store(99, Ordering::SeqCst);
        DEACTIVATED.store(false, Ordering::SeqCst);

        let callbacks = AuthorizationCallbacks {
            version: K_AUTHORIZATION_CALLBACKS_VERSION,
            set_result: Some(mock_set_result),
            request_interrupt: None,
            did_deactivate: Some(mock_did_deactivate),
            get_context_value: None,
            set_context_value: None,
            get_hint_value: None,
            set_hint_value: None,
            get_arguments: None,
            get_session_id: None,
            get_immutable_hint_value: None,
            get_la_context: None,
            get_token_identities: None,
            get_tk_token_watcher: None,
            remove_hint_value: None,
            remove_context_value: None,
        };

        let mut plugin: AuthorizationPluginRef = std::ptr::null_mut();
        let mut iface: *const AuthorizationPluginInterface = std::ptr::null();
        let rc = unsafe { AuthorizationPluginCreate(&callbacks, &mut plugin, &mut iface) };
        assert_eq!(rc, ERR_SUCCESS);
        assert!(!plugin.is_null());
        assert!(!iface.is_null());

        let iface_ref = unsafe { &*iface };
        assert_eq!(iface_ref.version, K_AUTHORIZATION_PLUGIN_INTERFACE_VERSION);

        let mut mech: AuthorizationMechanismRef = std::ptr::null_mut();
        let mech_name = b"guardian\0";
        let dummy_engine = 0x1234usize as AuthorizationEngineRef;
        let rc_create = unsafe {
            (iface_ref.mechanism_create.unwrap())(
                plugin,
                dummy_engine,
                mech_name.as_ptr().cast(),
                &mut mech,
            )
        };
        assert_eq!(rc_create, ERR_SUCCESS);

        // Verify <10ms unblocked passthrough when lease does not exist.
        let t0 = Instant::now();
        let missing_lease = std::env::temp_dir().join("anycu-nonexistent-lease.json");
        let rc_fast =
            unsafe { mechanism_invoke_with_lease_path(dummy_engine, &callbacks, &missing_lease) };
        let elapsed = t0.elapsed();
        assert_eq!(rc_fast, ERR_SUCCESS);
        assert_eq!(LAST_RESULT.load(Ordering::SeqCst), AuthorizationResult::Allow as u32);
        assert!(
            elapsed.as_millis() < 10,
            "fast-path exceeded 10ms: {elapsed:?}"
        );

        assert_eq!(unsafe { (iface_ref.mechanism_deactivate.unwrap())(mech) }, ERR_SUCCESS);
        assert!(DEACTIVATED.load(Ordering::SeqCst));
        assert_eq!(unsafe { (iface_ref.mechanism_destroy.unwrap())(mech) }, ERR_SUCCESS);
        assert_eq!(unsafe { (iface_ref.plugin_destroy.unwrap())(plugin) }, ERR_SUCCESS);
    }

    #[test]
    fn rejects_invalid_callbacks_version_and_null_pointers() {
        let bad_callbacks = AuthorizationCallbacks {
            version: u32::MAX,
            set_result: Some(mock_set_result),
            request_interrupt: None,
            did_deactivate: Some(mock_did_deactivate),
            get_context_value: None,
            set_context_value: None,
            get_hint_value: None,
            set_hint_value: None,
            get_arguments: None,
            get_session_id: None,
            get_immutable_hint_value: None,
            get_la_context: None,
            get_token_identities: None,
            get_tk_token_watcher: None,
            remove_hint_value: None,
            remove_context_value: None,
        };
        let mut plugin: AuthorizationPluginRef = std::ptr::null_mut();
        let mut iface: *const AuthorizationPluginInterface = std::ptr::null();
        assert_eq!(
            unsafe { AuthorizationPluginCreate(&bad_callbacks, &mut plugin, &mut iface) },
            ERR_INTERNAL
        );
        assert_eq!(
            unsafe { AuthorizationPluginCreate(std::ptr::null(), &mut plugin, &mut iface) },
            ERR_INTERNAL
        );
    }

    #[test]
    fn catch_abi_converts_panic_to_internal_error() {
        let rc = catch_abi(|| panic!("simulated plugin panic"));
        assert_eq!(rc, ERR_INTERNAL);
    }
}
