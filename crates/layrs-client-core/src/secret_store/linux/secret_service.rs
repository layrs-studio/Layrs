//! The Secret Service of the desktop session (GNOME Keyring, KWallet,
//! KeePassXC), through the system's libsecret. The library is opened at run
//! time, so that Layrs starts on a computer that has neither.
use super::super::SecretStoreError;
use std::{
    ffi::{c_char, c_int, c_void, CStr, CString},
    mem, ptr,
    sync::OnceLock,
};

const LABEL: &CStr = c"Layrs access token";
const ATTRIBUTE: &CStr = c"target";
const SESSION_BUS: c_int = 2;
const SERVICE_UNKNOWN: c_int = 2;
const NAME_HAS_NO_OWNER: c_int = 3;

/// `SecretSchema` of libsecret.
#[repr(C)]
struct Schema {
    name: *const c_char,
    flags: c_int,
    attributes: [SchemaAttribute; 32],
    reserved: c_int,
    reserved_pointers: [*mut c_void; 7],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SchemaAttribute {
    name: *const c_char,
    kind: c_int,
}

// SAFETY: every pointer of the schema is null or names a static string.
unsafe impl Sync for Schema {}

static SCHEMA: Schema = {
    let mut attributes = [SchemaAttribute {
        name: ptr::null(),
        kind: 0,
    }; 32];
    attributes[0].name = ATTRIBUTE.as_ptr();
    Schema {
        name: c"dev.layrs.studio.desktop".as_ptr(),
        flags: 0,
        attributes,
        reserved: 0,
        reserved_pointers: [ptr::null_mut(); 7],
    }
};

/// `GError` of GLib.
#[repr(C)]
struct GError {
    domain: u32,
    code: c_int,
    message: *const c_char,
}

type ErrorSlot = *mut *mut GError;

/// The functions of libsecret and GLib that Layrs calls.
pub(super) struct SecretService {
    store: unsafe extern "C" fn(
        *const Schema,
        *const c_char,
        *const c_char,
        *const c_char,
        *mut c_void,
        ErrorSlot,
        ...
    ) -> c_int,
    lookup: unsafe extern "C" fn(*const Schema, *mut c_void, ErrorSlot, ...) -> *mut c_char,
    clear: unsafe extern "C" fn(*const Schema, *mut c_void, ErrorSlot, ...) -> c_int,
    free_password: unsafe extern "C" fn(*mut c_char),
    free_error: unsafe extern "C" fn(*mut GError),
    bus_error_domain: unsafe extern "C" fn() -> u32,
}

impl SecretService {
    /// The service of this session, `None` when there is no libsecret, no
    /// session bus or no service on it.
    pub(super) fn of_session() -> Result<Option<&'static Self>, SecretStoreError> {
        static LOADED: OnceLock<Option<SecretService>> = OnceLock::new();
        let Some(service) = LOADED.get_or_init(Self::load) else {
            return Ok(None);
        };
        // Only a request tells a bus with a service from a bus without one.
        match service.find(c"") {
            Ok(_) => Ok(Some(service)),
            Err(failure) if failure.no_service => Ok(None),
            Err(failure) => Err(failure.into()),
        }
    }

    fn load() -> Option<Self> {
        // SAFETY: the library stays open for the life of the process, and each
        // symbol has the type its C header declares. dlsym also searches the
        // GLib libraries that libsecret itself links.
        unsafe {
            let library = libc::dlopen(c"libsecret-1.so.0".as_ptr(), libc::RTLD_NOW);
            if library.is_null() {
                return None;
            }
            let service = Self {
                store: symbol(library, c"secret_password_store_sync")?,
                lookup: symbol(library, c"secret_password_lookup_sync")?,
                clear: symbol(library, c"secret_password_clear_sync")?,
                free_password: symbol(library, c"secret_password_free")?,
                free_error: symbol(library, c"g_error_free")?,
                bus_error_domain: symbol(library, c"g_dbus_error_quark")?,
            };
            service.keep_session_bus(library).then_some(service)
        }
    }

    /// Connects to the session bus, once for the process: GLib shares this
    /// connection with libsecret. By default it ends the process when the bus
    /// closes, which must not happen in the middle of a transfer.
    ///
    /// # Safety
    /// `library` is an open libsecret.
    unsafe fn keep_session_bus(&self, library: *mut c_void) -> bool {
        type Connect = unsafe extern "C" fn(c_int, *mut c_void, ErrorSlot) -> *mut c_void;
        type SetExitOnClose = unsafe extern "C" fn(*mut c_void, c_int);
        let (Some(connect), Some(set_exit_on_close)) = (
            symbol::<Connect>(library, c"g_bus_get_sync"),
            symbol::<SetExitOnClose>(library, c"g_dbus_connection_set_exit_on_close"),
        ) else {
            return false;
        };
        let bus = self.call(|error| connect(SESSION_BUS, ptr::null_mut(), error));
        let Ok(bus) = bus else {
            return false;
        };
        set_exit_on_close(bus, 0);
        true
    }

    pub(super) fn store(&self, target_name: &str, secret: &str) -> Result<(), SecretStoreError> {
        let target_name = c_string(target_name)?;
        let secret = c_string(secret)?;
        // SAFETY: the strings outlive the call; the attributes end with null.
        self.call(|error| unsafe {
            (self.store)(
                &SCHEMA,
                ptr::null(),
                LABEL.as_ptr(),
                secret.as_ptr(),
                ptr::null_mut(),
                error,
                ATTRIBUTE.as_ptr(),
                target_name.as_ptr(),
                ptr::null::<c_char>(),
            )
        })?;
        Ok(())
    }

    pub(super) fn lookup(&self, target_name: &str) -> Result<Option<String>, SecretStoreError> {
        let secret = self.find(&c_string(target_name)?)?;
        secret
            .map(|secret| {
                String::from_utf8(secret).map_err(|_| {
                    SecretStoreError::InvalidSecret(
                        "The desktop's keyring returned a non UTF-8 Layrs token.".to_string(),
                    )
                })
            })
            .transpose()
    }

    pub(super) fn clear(&self, target_name: &str) -> Result<(), SecretStoreError> {
        let target_name = c_string(target_name)?;
        // SAFETY: as in `store`.
        self.call(|error| unsafe {
            (self.clear)(
                &SCHEMA,
                ptr::null_mut(),
                error,
                ATTRIBUTE.as_ptr(),
                target_name.as_ptr(),
                ptr::null::<c_char>(),
            )
        })?;
        Ok(())
    }

    fn find(&self, target_name: &CStr) -> Result<Option<Vec<u8>>, Failure> {
        // SAFETY: as in `store`.
        let secret = self.call(|error| unsafe {
            (self.lookup)(
                &SCHEMA,
                ptr::null_mut(),
                error,
                ATTRIBUTE.as_ptr(),
                target_name.as_ptr(),
                ptr::null::<c_char>(),
            )
        })?;
        if secret.is_null() {
            return Ok(None);
        }
        // SAFETY: a found password is a null-terminated string that belongs to
        // the caller, freed here once copied.
        unsafe {
            let bytes = CStr::from_ptr(secret).to_bytes().to_vec();
            (self.free_password)(secret);
            Ok(Some(bytes))
        }
    }

    /// The answer of a GLib function that reports its failure in an error slot.
    fn call<T>(&self, function: impl FnOnce(ErrorSlot) -> T) -> Result<T, Failure> {
        let mut error: *mut GError = ptr::null_mut();
        let answer = function(&mut error);
        if error.is_null() {
            return Ok(answer);
        }
        // SAFETY: a set slot holds an error that belongs to the caller, whose
        // message is a null-terminated string.
        unsafe {
            let GError {
                domain,
                code,
                message,
            } = *error;
            let failure = Failure {
                no_service: domain == (self.bus_error_domain)()
                    && matches!(code, SERVICE_UNKNOWN | NAME_HAS_NO_OWNER),
                message: CStr::from_ptr(message).to_string_lossy().into_owned(),
            };
            (self.free_error)(error);
            Err(failure)
        }
    }
}

struct Failure {
    no_service: bool,
    message: String,
}

impl From<Failure> for SecretStoreError {
    fn from(failure: Failure) -> Self {
        Self::Unavailable(format!(
            "the desktop's keyring refused ({}). Unlock it and try again, or set \
             DBUS_SESSION_BUS_ADDRESS=disabled: to sign in without it; the token then goes to a \
             private file, not encrypted.",
            failure.message
        ))
    }
}

/// # Safety
/// `T` is the type of the C function `name`.
unsafe fn symbol<T: Copy>(library: *mut c_void, name: &CStr) -> Option<T> {
    const { assert!(mem::size_of::<T>() == mem::size_of::<*mut c_void>()) };
    let address = libc::dlsym(library, name.as_ptr());
    (!address.is_null()).then(|| mem::transmute_copy(&address))
}

fn c_string(value: &str) -> Result<CString, SecretStoreError> {
    CString::new(value).map_err(|_| {
        SecretStoreError::InvalidSecret("A Layrs token cannot contain a null byte.".to_string())
    })
}
