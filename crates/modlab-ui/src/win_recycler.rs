//! The Windows recycle bin, for `modlab_core::trash` (emptying ModLab's own
//! trash). The Core knows no operating system; this is the host's side.
//!
//! **The promise** (`Recycler::recycle`): the item reaches the bin, or the call
//! fails and the item is exactly where it was. Never a silent permanent
//! deletion. Windows alone does not give that, which was measured, not
//! assumed:
//!
//! - With `FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOFX_EARLYFAILURE |
//!   FOFX_RECYCLEONDELETE`, an item on a volume with no recycle bin is **deleted
//!   for good, with a success code**. `FOF_WANTNUKEWARNING` does not change it
//!   either (it only brings back a dialog, which `FOF_NOCONFIRMATION` and
//!   `FOF_SILENT` hide). The shell tells the sink through the flags of
//!   `PreDeleteItem`: `TSF_DELETE_RECYCLE_IF_POSSIBLE` (0x80) is present when
//!   the item will be recycled and absent when it will be deleted.
//! - So a progress sink watches every delete and **vetoes** (returns an error
//!   from `PreDeleteItem`) any item for which that bit is absent. A vetoed item
//!   is untouched (measured: the file survived, `PerformOperations` answered
//!   « opération abandonnée »).
//! - The veto cannot see an item that is too big for the bin's capacity: the
//!   shell announces `RECYCLE_IF_POSSIBLE` for it and decides later. That case
//!   is refused **before** the call, from the bin's own settings in the
//!   registry ([`bin_refusal`]), with a safety margin.
//!
//! Flags: `FOF_ALLOWUNDO` and `FOFX_RECYCLEONDELETE` ask for the bin (the
//! second is the IFileOperation spelling: « recycle when deleting, rather than
//! permanently deleting »); `FOF_NOCONFIRMATION` and `FOF_SILENT` remove the
//! dialogs and the progress window (a blocked dialog would hang the worker);
//! `FOF_NOERRORUI` removes the error dialogs and is what makes
//! `FOFX_EARLYFAILURE` (« fail as soon as a single error occurs », « applies
//! only when using FOF_NOERRORUI ») effective. None of them is a safeguard
//! against permanent deletion by itself: the sink is.
//!
//! The sink is a hand-written COM object: the `#[implement]` macro of the
//! `windows` crate needs `windows-core` as a direct dependency, and this crate
//! adds none.

use modlab_core::trash::{format_size, RecycleError, Recycler, Refusal};
use std::path::Path;

/// Of the bin's capacity, the share an item may use before it is treated as too
/// big. Margin on purpose: a wrong « fine » is a silent permanent deletion, a
/// wrong « too big » only keeps the item and asks the user.
const CAPACITY_SHARE_PERCENT: u64 = 90;

/// Said when the bin could take an item but has no room left (it is full, or
/// the batch filled it). Such an item is never offered for deletion.
pub(crate) const NO_ROOM: &str =
    "Pas assez de place dans la corbeille Windows : vide-la, puis réessaie.";

/// What the system says about the recycle bin of one volume.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BinSettings {
    /// `MaxCapacity` of the volume's key under `BitBucket\Volume`, in MiB.
    pub capacity_mib: Option<u32>,
    /// `NukeOnDelete`: « Ne pas déplacer les fichiers vers la corbeille ».
    pub nuke_on_delete: Option<bool>,
    /// Size of the volume, to estimate a capacity when the key does not exist
    /// yet (Windows creates it on first use; its default is about 5 % of the
    /// volume, measured on this machine at 5.1 to 5.4 %).
    pub volume_bytes: Option<u64>,
    /// What the bin holds right now (`SHQueryRecycleBinW`, read only), read
    /// once per volume at the start of a run.
    pub used_bytes: Option<u64>,
}

/// Would the bin refuse an item of `bytes`, going by its settings, what it
/// already holds and what the run has already sent (`sent_in_batch`)? Windows
/// makes room for a new item by deleting the oldest ones of the user's bin for
/// good, so an item that would not fit next to what is there is refused too.
/// `None` means « no known reason ». A reason that rests on an estimated
/// capacity (no registry key) says « estimée ».
pub(crate) fn bin_refusal(bytes: u64, sent_in_batch: u64, bin: &BinSettings) -> Option<Refusal> {
    if bin.nuke_on_delete == Some(true) {
        return Some(Refusal::Unrecyclable(
            "la corbeille est désactivée sur ce disque (« supprimer directement »)".to_string(),
        ));
    }
    let (capacity, estimated) = match (bin.capacity_mib, bin.volume_bytes) {
        (Some(mib), _) => (u64::from(mib) * 1024 * 1024, false),
        (None, Some(total)) => (total / 20, true),
        (None, None) => return None,
    };
    let capacity_text = if estimated {
        format!("capacité estimée à {}", format_size(capacity))
    } else {
        format!("capacité {}", format_size(capacity))
    };
    let limit = capacity / 100 * CAPACITY_SHARE_PERCENT;
    if bytes > limit {
        return Some(Refusal::Unrecyclable(format!(
            "plus grand que ce que la corbeille de ce disque peut recevoir ({capacity_text})"
        )));
    }
    let held = bin.used_bytes.unwrap_or(0).saturating_add(sent_in_batch);
    if held.saturating_add(bytes) > limit {
        return Some(Refusal::NoRoom(NO_ROOM.to_string()));
    }
    None
}

/// The Windows recycle bin as a [`Recycler`]. Create it on the worker thread
/// that will use it: it initializes COM there and undoes it on drop.
pub(crate) struct WindowsRecycler {
    /// What each volume's bin held when this recycler first asked, by mount
    /// point. Read once: the run adds what it sends itself (`sent_in_batch`).
    #[cfg(windows)]
    used: std::cell::RefCell<std::collections::HashMap<String, Option<u64>>>,
    #[cfg(windows)]
    _com: imp::ComApartment,
}

impl WindowsRecycler {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(windows)]
            used: std::cell::RefCell::default(),
            #[cfg(windows)]
            _com: imp::ComApartment::enter(),
        }
    }
}

impl Recycler for WindowsRecycler {
    fn refusal_in_advance(&self, path: &Path, bytes: u64, sent_in_batch: u64) -> Option<Refusal> {
        #[cfg(windows)]
        {
            let (mount, mut bin) = imp::bin_settings(path)?;
            bin.used_bytes = *self
                .used
                .borrow_mut()
                .entry(mount.clone())
                .or_insert_with(|| imp::bin_used_bytes(&mount));
            bin_refusal(bytes, sent_in_batch, &bin)
        }
        #[cfg(not(windows))]
        {
            let _ = (path, bytes, sent_in_batch);
            Some(Refusal::Unrecyclable(
                "la corbeille Windows n'existe pas sur ce système".to_string(),
            ))
        }
    }

    fn recycle(&self, path: &Path) -> Result<(), RecycleError> {
        #[cfg(windows)]
        {
            imp::recycle(path)
        }
        #[cfg(not(windows))]
        {
            let _ = path;
            Err(RecycleError::Failed(
                "la corbeille Windows n'existe pas sur ce système".to_string(),
            ))
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::{BinSettings, RecycleError};
    use std::ffi::c_void;
    use std::path::Path;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
    use windows::core::{IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{E_ABORT, E_NOINTERFACE, E_POINTER, S_OK};
    use windows::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    use windows::Win32::UI::Shell::{
        FileOperation, IFileOperation, IFileOperationProgressSink, IFileOperationProgressSink_Vtbl,
        IShellItem, SHCreateItemFromParsingName, SHQueryRecycleBinW, FOFX_EARLYFAILURE,
        FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
        SHQUERYRBINFO, TSF_DELETE_RECYCLE_IF_POSSIBLE,
    };

    // ---- COM apartment ----------------------------------------------------

    /// COM initialized on this thread, undone on drop. Not `Send`: it belongs
    /// to the thread that created it.
    pub(super) struct ComApartment {
        initialized: bool,
        _not_send: std::marker::PhantomData<*const ()>,
    }

    impl ComApartment {
        pub(super) fn enter() -> Self {
            // SAFETY: plain COM initialization of the current thread. A thread
            // already in another mode answers an error: it is used as it is and
            // not uninitialized.
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            Self {
                initialized: hr.is_ok(),
                _not_send: std::marker::PhantomData,
            }
        }
    }

    impl Drop for ComApartment {
        fn drop(&mut self) {
            if self.initialized {
                // SAFETY: balances the successful CoInitializeEx of `enter`.
                unsafe { CoUninitialize() };
            }
        }
    }

    // ---- The progress sink that vetoes a permanent deletion ---------------

    /// What the shell told the sink about the one delete we asked for.
    #[repr(C)]
    pub(super) struct GuardSink {
        /// Must stay the first field: a COM interface pointer points at it.
        vtbl: *const IFileOperationProgressSink_Vtbl,
        pub(super) refs: AtomicU32,
        /// `PreDeleteItem` found the recycle bit absent and refused the delete.
        pub(super) vetoed: AtomicBool,
        pub(super) post_seen: AtomicBool,
        pub(super) post_hr: AtomicI32,
        /// `PostDeleteItem` got a new item: the one now in the bin.
        pub(super) in_bin: AtomicBool,
    }

    // SAFETY (all `sink_*` functions): the shell calls them with the pointer
    // we gave it, which is a live `GuardSink` while its reference count is
    // above zero (`WindowsRecycler::recycle` holds one reference until it has
    // read the result).
    unsafe fn sink<'a>(this: *mut c_void) -> &'a GuardSink {
        unsafe { &*(this as *const GuardSink) }
    }

    unsafe extern "system" fn sink_query_interface(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        if out.is_null() || iid.is_null() {
            return E_POINTER;
        }
        unsafe {
            *out = ptr::null_mut();
            let iid = &*iid;
            if *iid == IUnknown::IID || *iid == IFileOperationProgressSink::IID {
                sink(this).refs.fetch_add(1, Ordering::AcqRel);
                *out = this;
                S_OK
            } else {
                E_NOINTERFACE
            }
        }
    }

    unsafe extern "system" fn sink_add_ref(this: *mut c_void) -> u32 {
        unsafe { sink(this).refs.fetch_add(1, Ordering::AcqRel) + 1 }
    }

    unsafe extern "system" fn sink_release(this: *mut c_void) -> u32 {
        unsafe {
            let left = sink(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
            if left == 0 {
                drop(Box::from_raw(this as *mut GuardSink));
            }
            left
        }
    }

    unsafe extern "system" fn sink_pre_delete(
        this: *mut c_void,
        flags: u32,
        _item: *mut c_void,
    ) -> HRESULT {
        // The recycle bit absent means « this delete is permanent »: refuse it.
        if flags & (TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32) == 0 {
            unsafe { sink(this).vetoed.store(true, Ordering::Release) };
            return E_ABORT;
        }
        S_OK
    }

    unsafe extern "system" fn sink_post_delete(
        this: *mut c_void,
        _flags: u32,
        _item: *mut c_void,
        result: HRESULT,
        newly_created: *mut c_void,
    ) -> HRESULT {
        unsafe {
            let sink = sink(this);
            sink.post_hr.store(result.0, Ordering::Release);
            sink.in_bin
                .store(!newly_created.is_null(), Ordering::Release);
            sink.post_seen.store(true, Ordering::Release);
        }
        S_OK
    }

    unsafe extern "system" fn sink_start(_: *mut c_void) -> HRESULT {
        S_OK
    }
    unsafe extern "system" fn sink_finish(_: *mut c_void, _: HRESULT) -> HRESULT {
        S_OK
    }
    unsafe extern "system" fn sink_pre_rename(
        _: *mut c_void,
        _: u32,
        _: *mut c_void,
        _: PCWSTR,
    ) -> HRESULT {
        S_OK
    }
    unsafe extern "system" fn sink_post_rename(
        _: *mut c_void,
        _: u32,
        _: *mut c_void,
        _: PCWSTR,
        _: HRESULT,
        _: *mut c_void,
    ) -> HRESULT {
        S_OK
    }
    unsafe extern "system" fn sink_pre_two(
        _: *mut c_void,
        _: u32,
        _: *mut c_void,
        _: *mut c_void,
        _: PCWSTR,
    ) -> HRESULT {
        S_OK
    }
    unsafe extern "system" fn sink_post_two(
        _: *mut c_void,
        _: u32,
        _: *mut c_void,
        _: *mut c_void,
        _: PCWSTR,
        _: HRESULT,
        _: *mut c_void,
    ) -> HRESULT {
        S_OK
    }
    unsafe extern "system" fn sink_pre_new(
        _: *mut c_void,
        _: u32,
        _: *mut c_void,
        _: PCWSTR,
    ) -> HRESULT {
        S_OK
    }
    unsafe extern "system" fn sink_post_new(
        _: *mut c_void,
        _: u32,
        _: *mut c_void,
        _: PCWSTR,
        _: PCWSTR,
        _: u32,
        _: HRESULT,
        _: *mut c_void,
    ) -> HRESULT {
        S_OK
    }
    unsafe extern "system" fn sink_progress(_: *mut c_void, _: u32, _: u32) -> HRESULT {
        S_OK
    }
    unsafe extern "system" fn sink_timer(_: *mut c_void) -> HRESULT {
        S_OK
    }

    static SINK_VTBL: IFileOperationProgressSink_Vtbl = IFileOperationProgressSink_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: sink_query_interface,
            AddRef: sink_add_ref,
            Release: sink_release,
        },
        StartOperations: sink_start,
        FinishOperations: sink_finish,
        PreRenameItem: sink_pre_rename,
        PostRenameItem: sink_post_rename,
        PreMoveItem: sink_pre_two,
        PostMoveItem: sink_post_two,
        PreCopyItem: sink_pre_two,
        PostCopyItem: sink_post_two,
        PreDeleteItem: sink_pre_delete,
        PostDeleteItem: sink_post_delete,
        PreNewItem: sink_pre_new,
        PostNewItem: sink_post_new,
        UpdateProgress: sink_progress,
        ResetTimer: sink_timer,
        PauseTimer: sink_timer,
        ResumeTimer: sink_timer,
    };

    /// A new sink with one reference, owned by the returned interface.
    pub(super) fn new_sink() -> (IFileOperationProgressSink, *const GuardSink) {
        let raw = Box::into_raw(Box::new(GuardSink {
            vtbl: &SINK_VTBL,
            refs: AtomicU32::new(1),
            vetoed: AtomicBool::new(false),
            post_seen: AtomicBool::new(false),
            post_hr: AtomicI32::new(0),
            in_bin: AtomicBool::new(false),
        }));
        // SAFETY: `raw` is a valid COM object (vtable first) with one
        // reference, which the interface takes over and releases on drop.
        let iface = unsafe { IFileOperationProgressSink::from_raw(raw as *mut c_void) };
        (iface, raw as *const GuardSink)
    }

    // ---- Sending one item ---------------------------------------------------

    /// What the shell is given: an ABSOLUTE path without the verbatim prefix.
    /// The shell resolves nothing relative (`.modlab-dev\trash\x`, the data
    /// root of a `tauri dev` run, answered « fichier introuvable » or
    /// « paramètre incorrect », measured) and does not parse `\\?\C:\x`.
    pub(super) fn shell_path(path: &Path) -> String {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let text = absolute.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = text.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            text.into_owned()
        }
    }

    fn failed(context: &str, err: windows::core::Error) -> RecycleError {
        RecycleError::Failed(format!("{context} : {}", err.message().trim()))
    }

    pub(super) fn recycle(path: &Path) -> Result<(), RecycleError> {
        let wide = HSTRING::from(shell_path(path));
        // SAFETY: COM calls on the current thread, which `WindowsRecycler`
        // initialized. Every interface is released before the function ends.
        unsafe {
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)
                .map_err(|e| failed("Windows n'a pas ouvert son service de fichiers", e))?;
            op.SetOperationFlags(
                FOF_ALLOWUNDO
                    | FOFX_RECYCLEONDELETE
                    | FOF_NOCONFIRMATION
                    | FOF_SILENT
                    | FOF_NOERRORUI
                    | FOFX_EARLYFAILURE,
            )
            .map_err(|e| failed("Windows a refusé les réglages de l'envoi", e))?;
            let item: IShellItem = SHCreateItemFromParsingName(&wide, None)
                .map_err(|e| failed("Windows ne trouve pas l'élément", e))?;
            let (guard, state) = new_sink();
            op.DeleteItem(&item, &guard)
                .map_err(|e| failed("Windows n'a pas accepté l'élément", e))?;
            let performed = op.PerformOperations();
            let aborted = op.GetAnyOperationsAborted().map(|b| b.as_bool());
            let state = &*state;

            if state.vetoed.load(Ordering::Acquire) {
                return Err(RecycleError::CannotRecycle(
                    "Windows ne peut pas l'envoyer à sa corbeille (disque sans corbeille ou « supprimer directement »)"
                        .to_string(),
                ));
            }
            if let Err(err) = performed {
                return Err(failed("Windows n'a pas pu envoyer l'élément", err));
            }
            if aborted.unwrap_or(true) {
                return Err(RecycleError::Failed(
                    "Windows a abandonné l'envoi".to_string(),
                ));
            }
            if !state.post_seen.load(Ordering::Acquire) {
                return Err(RecycleError::Failed(
                    "Windows n'a pas traité l'élément".to_string(),
                ));
            }
            let hr = HRESULT(state.post_hr.load(Ordering::Acquire));
            if hr.is_err() {
                return Err(failed(
                    "Windows n'a pas pu envoyer l'élément",
                    windows::core::Error::from(hr),
                ));
            }
            if !state.in_bin.load(Ordering::Acquire) {
                // Not expected (the veto stops every delete that is not a
                // recycle), but never reported as a success: the item is not
                // in the bin. It was deleted for good: an incident.
                return Err(RecycleError::Lost(
                    "Windows a répondu « fait » sans envoyer l'élément à sa corbeille : il a été supprimé définitivement"
                        .to_string(),
                ));
            }
            Ok(())
        }
    }

    // ---- The bin's settings (read only) --------------------------------------

    /// The mount point (`F:`) and the volume GUID (`{50b1d42b-…}`) of the
    /// volume holding `path`.
    fn volume_of(path: &Path) -> Option<(String, String)> {
        let wide = HSTRING::from(shell_path(path));
        let mut mount = [0u16; 520];
        let mut name = [0u16; 520];
        // SAFETY: buffers are owned and sized; both calls only read the system.
        unsafe {
            GetVolumePathNameW(&wide, &mut mount).ok()?;
            GetVolumeNameForVolumeMountPointW(PCWSTR(mount.as_ptr()), &mut name).ok()?;
        }
        let mount_len = mount.iter().position(|&c| c == 0)?;
        let mount_text = String::from_utf16(&mount[..mount_len]).ok()?;
        let len = name.iter().position(|&c| c == 0)?;
        let text = String::from_utf16(&name[..len]).ok()?;
        let open = text.find('{')?;
        let close = text.find('}')?;
        Some((mount_text, text[open..=close].to_ascii_lowercase()))
    }

    fn registry_dword(subkey: &str, value: &str) -> Option<u32> {
        let subkey = HSTRING::from(subkey);
        let value = HSTRING::from(value);
        let mut data = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        // SAFETY: read-only query of one DWORD into a local.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &subkey,
                &value,
                RRF_RT_REG_DWORD,
                None,
                Some(&mut data as *mut u32 as *mut c_void),
                Some(&mut size),
            )
        };
        (status.0 == 0).then_some(data)
    }

    /// `GetDiskFreeSpaceExW` wants a directory: the volume's mount point.
    fn volume_total_bytes(mount: &str) -> Option<u64> {
        let wide = HSTRING::from(mount);
        let mut total = 0u64;
        // SAFETY: reads the system, writes one local.
        unsafe { GetDiskFreeSpaceExW(&wide, None, Some(&mut total), None).ok()? };
        Some(total)
    }

    /// What Windows says about the bin of the volume holding `path`. `None`
    /// when the volume cannot be identified (a network share: no bin, and the
    /// sink refuses the delete anyway).
    pub(super) fn bin_settings(path: &Path) -> Option<(String, BinSettings)> {
        let (mount, guid) = volume_of(path)?;
        let key =
            format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{guid}");
        let settings = BinSettings {
            capacity_mib: registry_dword(&key, "MaxCapacity"),
            nuke_on_delete: registry_dword(&key, "NukeOnDelete").map(|v| v != 0),
            volume_bytes: volume_total_bytes(&mount),
            used_bytes: None,
        };
        Some((mount, settings))
    }

    /// What the current user's bin holds on the volume mounted at `mount`
    /// (`SHQueryRecycleBinW`, read only).
    pub(super) fn bin_used_bytes(mount: &str) -> Option<u64> {
        let root = HSTRING::from(mount);
        let mut info = SHQUERYRBINFO {
            cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
            i64Size: 0,
            i64NumItems: 0,
        };
        // SAFETY: `info` is a local with its size set, as the call requires.
        unsafe { SHQueryRecycleBinW(&root, &mut info).ok()? };
        u64::try_from(info.i64Size).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;

    fn bin(capacity_mib: Option<u32>) -> BinSettings {
        BinSettings {
            capacity_mib,
            nuke_on_delete: Some(false),
            volume_bytes: Some(1000 * GIB),
            used_bytes: None,
        }
    }

    #[test]
    fn an_item_under_the_capacity_has_no_known_reason_to_be_refused() {
        assert_eq!(bin_refusal(10 * GIB, 0, &bin(Some(49_700))), None);
        assert_eq!(bin_refusal(0, 0, &bin(Some(49_700))), None);
    }

    #[test]
    fn an_item_over_the_capacity_is_refused_and_the_reason_names_the_capacity() {
        let why = bin_refusal(60 * GIB, 0, &bin(Some(49_700))).unwrap();
        assert!(
            matches!(why, Refusal::Unrecyclable(_)),
            "too big is the deletable kind"
        );
        let why = why.reason();
        assert!(why.contains("capacité 48,5 Go"), "{why}");
    }

    #[test]
    fn an_item_near_the_capacity_is_refused_too_a_safety_margin() {
        let cap = 49_700_u64 * MIB;
        assert!(bin_refusal(cap, 0, &bin(Some(49_700))).is_some());
        assert!(bin_refusal(cap / 100 * 95, 0, &bin(Some(49_700))).is_some());
        assert!(bin_refusal(cap / 100 * 80, 0, &bin(Some(49_700))).is_none());
    }

    #[test]
    fn a_volume_that_deletes_directly_refuses_everything() {
        let nuke = BinSettings {
            capacity_mib: Some(49_700),
            nuke_on_delete: Some(true),
            volume_bytes: Some(1000 * GIB),
            used_bytes: None,
        };
        let why = bin_refusal(1, 0, &nuke).unwrap();
        assert!(matches!(why, Refusal::Unrecyclable(_)));
        assert!(why.reason().contains("supprimer directement"));
    }

    #[test]
    fn without_a_key_the_capacity_is_estimated_at_five_percent_of_the_volume() {
        // 5 % of 1000 Go = 50 Go: 60 Go is refused, 10 Go is not.
        assert!(bin_refusal(60 * GIB, 0, &bin(None)).is_some());
        assert!(bin_refusal(10 * GIB, 0, &bin(None)).is_none());
    }

    #[test]
    fn nothing_known_about_the_volume_gives_no_reason() {
        assert_eq!(bin_refusal(1000 * GIB, 0, &BinSettings::default()), None);
    }

    #[test]
    fn a_reason_from_an_estimated_capacity_says_so() {
        let why = bin_refusal(60 * GIB, 0, &bin(None)).unwrap();
        let why = why.reason();
        assert!(why.contains("estimée"), "{why}");
        let known = bin_refusal(60 * GIB, 0, &bin(Some(49_700))).unwrap();
        let known = known.reason();
        assert!(!known.contains("estimée"), "{known}");
    }

    #[test]
    fn what_the_batch_already_sent_counts_against_the_capacity() {
        // Capacity 48,5 Go, limit 90 % = 43,7 Go. Two items of 25 Go each fit
        // one by one but not together.
        let b = bin(Some(49_700));
        assert_eq!(bin_refusal(25 * GIB, 0, &b), None);
        // Room, not size: never the kind that may be deleted.
        let why = bin_refusal(25 * GIB, 25 * GIB, &b).unwrap();
        assert_eq!(why, Refusal::NoRoom(NO_ROOM.to_string()));
    }

    #[test]
    fn a_bin_that_is_already_full_refuses_what_would_make_windows_purge_its_oldest_items() {
        let mut b = bin(Some(49_700));
        b.used_bytes = Some(40 * GIB);
        let why = bin_refusal(5 * GIB, 0, &b).unwrap();
        assert_eq!(why, Refusal::NoRoom(NO_ROOM.to_string()));
        b.used_bytes = Some(10 * GIB);
        assert_eq!(bin_refusal(5 * GIB, 0, &b), None);
        // The occupation and the batch add up.
        assert!(bin_refusal(5 * GIB, 35 * GIB, &b).is_some());
    }

    /// The sink is a hand-written COM object: it is driven here through its
    /// own vtable, exactly as the shell does. Nothing touches a recycle bin.
    #[cfg(windows)]
    mod sink {
        use super::super::imp::new_sink;
        use std::ffi::c_void;
        use std::ptr;
        use std::sync::atomic::Ordering;
        use windows::core::{Interface, GUID, HRESULT};
        use windows::Win32::Foundation::{E_ABORT, E_NOINTERFACE, S_OK};
        use windows::Win32::UI::Shell::TSF_DELETE_RECYCLE_IF_POSSIBLE;

        const RECYCLE: u32 = TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32;

        #[test]
        fn a_delete_that_will_recycle_is_let_through() {
            let (sink, raw) = new_sink();
            let vtbl = sink.vtable();
            // 0x282 is what the shell sent for a real recycle (measured).
            let hr = unsafe { (vtbl.PreDeleteItem)(sink.as_raw(), 0x282, ptr::null_mut()) };
            assert_eq!(hr, S_OK);
            assert_eq!(RECYCLE, 0x80);
            let hr = unsafe { (vtbl.PreDeleteItem)(sink.as_raw(), RECYCLE, ptr::null_mut()) };
            assert_eq!(hr, S_OK);
            assert!(!unsafe { &*raw }.vetoed.load(Ordering::Acquire));
        }

        #[test]
        fn a_delete_without_the_recycle_bit_is_vetoed() {
            let (sink, raw) = new_sink();
            let vtbl = sink.vtable();
            // 0x202 is what the shell sent on a volume without a bin (measured).
            let hr = unsafe { (vtbl.PreDeleteItem)(sink.as_raw(), 0x202, ptr::null_mut()) };
            assert_eq!(hr, E_ABORT);
            assert!(unsafe { &*raw }.vetoed.load(Ordering::Acquire));
            let (other, other_raw) = new_sink();
            let hr = unsafe { (other.vtable().PreDeleteItem)(other.as_raw(), 0, ptr::null_mut()) };
            assert_eq!(hr, E_ABORT);
            assert!(unsafe { &*other_raw }.vetoed.load(Ordering::Acquire));
        }

        #[test]
        fn post_delete_records_whether_an_item_reached_the_bin() {
            let (sink, raw) = new_sink();
            let vtbl = sink.vtable();
            let dummy = 1usize as *mut c_void; // never dereferenced by the sink
            let hr = unsafe {
                (vtbl.PostDeleteItem)(
                    sink.as_raw(),
                    RECYCLE,
                    ptr::null_mut(),
                    HRESULT(0x270008),
                    ptr::null_mut(),
                )
            };
            assert_eq!(hr, S_OK);
            let state = unsafe { &*raw };
            assert!(state.post_seen.load(Ordering::Acquire));
            assert!(
                !state.in_bin.load(Ordering::Acquire),
                "no new item: not in the bin"
            );
            let hr = unsafe {
                (vtbl.PostDeleteItem)(
                    sink.as_raw(),
                    RECYCLE,
                    ptr::null_mut(),
                    HRESULT(0x270008),
                    dummy,
                )
            };
            assert_eq!(hr, S_OK);
            assert!(state.in_bin.load(Ordering::Acquire));
            assert_eq!(state.post_hr.load(Ordering::Acquire), 0x270008);
        }

        #[test]
        fn query_interface_add_ref_and_release_keep_the_count_honest() {
            let (sink, raw) = new_sink();
            let state = unsafe { &*raw };
            assert_eq!(state.refs.load(Ordering::Acquire), 1);
            let vtbl = sink.vtable();

            // Known interfaces: the same object, one more reference each.
            let mut out: *mut c_void = ptr::null_mut();
            let hr = unsafe {
                (vtbl.base__.QueryInterface)(sink.as_raw(), &windows::core::IUnknown::IID, &mut out)
            };
            assert_eq!(hr, S_OK);
            assert_eq!(out, sink.as_raw());
            assert_eq!(state.refs.load(Ordering::Acquire), 2);
            let mut out2: *mut c_void = ptr::null_mut();
            let hr = unsafe {
                (vtbl.base__.QueryInterface)(
                    sink.as_raw(),
                    &windows::Win32::UI::Shell::IFileOperationProgressSink::IID,
                    &mut out2,
                )
            };
            assert_eq!(hr, S_OK);
            assert_eq!(state.refs.load(Ordering::Acquire), 3);

            // An interface it does not implement: refused, no reference taken.
            let mut none: *mut c_void = 1usize as *mut c_void;
            let other = GUID::from_u128(0x1234_5678_0000_0000_0000_0000_0000_0001);
            let hr = unsafe { (vtbl.base__.QueryInterface)(sink.as_raw(), &other, &mut none) };
            assert_eq!(hr, E_NOINTERFACE);
            assert!(none.is_null());
            assert_eq!(state.refs.load(Ordering::Acquire), 3);

            // AddRef / Release by hand, then give back the two QI references.
            assert_eq!(unsafe { (vtbl.base__.AddRef)(sink.as_raw()) }, 4);
            assert_eq!(unsafe { (vtbl.base__.Release)(sink.as_raw()) }, 3);
            assert_eq!(unsafe { (vtbl.base__.Release)(out) }, 2);
            assert_eq!(unsafe { (vtbl.base__.Release)(out2) }, 1);
            // Dropping `sink` releases the last one and frees the object
            // (no use of `state` after this line).
            drop(sink);
        }
    }

    /// The real recycle bin. **Sends a real file to the Windows recycle bin of
    /// the person who runs it**, so it runs only on purpose:
    /// `MODLAB_RECYCLE_TRIAL_FILE=<path of a throwaway file> cargo test -p
    /// modlab-ui --lib win_recycler -- --ignored --nocapture`.
    #[cfg(windows)]
    #[test]
    #[ignore = "sends a real file to the Windows recycle bin"]
    fn trial_a_throwaway_file_reaches_the_real_bin() {
        let Ok(file) = std::env::var("MODLAB_RECYCLE_TRIAL_FILE") else {
            return;
        };
        let file = std::path::PathBuf::from(file);
        assert!(file.is_file(), "the trial file must exist");
        let recycler = WindowsRecycler::new();
        assert_eq!(
            recycler.refusal_in_advance(&file, std::fs::metadata(&file).unwrap().len(), 0),
            None
        );
        recycler.recycle(&file).unwrap();
        assert!(!file.exists());
    }

    /// Volume without a bin (a `subst` drive): the delete must be refused and
    /// the file must survive. Set `MODLAB_RECYCLE_NOBIN_FILE` to a throwaway
    /// file on such a drive.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs a throwaway file on a volume without a recycle bin"]
    fn trial_a_volume_without_a_bin_refuses_and_keeps_the_file() {
        let Ok(file) = std::env::var("MODLAB_RECYCLE_NOBIN_FILE") else {
            return;
        };
        let file = std::path::PathBuf::from(file);
        assert!(file.is_file(), "the trial file must exist");
        let recycler = WindowsRecycler::new();
        let result = recycler.recycle(&file);
        assert!(
            matches!(result, Err(RecycleError::CannotRecycle(_))),
            "{result:?}"
        );
        assert!(file.exists(), "the file must still be there");
    }
}

#[cfg(all(test, windows))]
mod read_only_trial {
    use super::*;

    /// Reads (never writes) the bin's settings for the volume of
    /// `MODLAB_RECYCLE_SETTINGS_PATH` and prints the decision for
    /// `MODLAB_RECYCLE_SETTINGS_BYTES` bytes. Sends nothing anywhere.
    #[test]
    #[ignore = "prints what Windows says about a volume's recycle bin"]
    fn the_bin_settings_of_a_volume_are_read() {
        let (Ok(path), Ok(bytes)) = (
            std::env::var("MODLAB_RECYCLE_SETTINGS_PATH"),
            std::env::var("MODLAB_RECYCLE_SETTINGS_BYTES"),
        ) else {
            return;
        };
        let bytes: u64 = bytes.parse().unwrap();
        let settings = imp::bin_settings(Path::new(&path)).map(|(mount, mut bin)| {
            bin.used_bytes = imp::bin_used_bytes(&mount);
            bin
        });
        println!("settings = {settings:?}");
        println!(
            "decision = {:?}",
            settings.and_then(|bin| bin_refusal(bytes, 0, &bin))
        );
    }
}

#[cfg(all(test, windows))]
mod relative_paths {
    use super::*;

    #[test]
    fn the_shell_is_always_given_an_absolute_path() {
        // The data root of `tauri dev` is the relative `.modlab-dev`.
        let given = imp::shell_path(Path::new(r".modlab-dev\trash\48260-1-2-3"));
        assert!(Path::new(&given).is_absolute(), "{given}");
        assert!(
            given.ends_with(r"\.modlab-dev\trash\48260-1-2-3"),
            "{given}"
        );
        assert!(!given.starts_with(r"\\?\"), "{given}");
        // The verbatim prefix is dropped, an absolute path is kept.
        assert_eq!(imp::shell_path(Path::new(r"\\?\C:\a\b")), r"C:\a\b");
        assert_eq!(imp::shell_path(Path::new(r"C:\a\b")), r"C:\a\b");
        assert_eq!(
            imp::shell_path(Path::new(r"\\?\UNC\srv\share\x")),
            r"\\srv\share\x"
        );
    }

    /// A RELATIVE path, as `tauri dev` gives (data root `.modlab-dev`), on a
    /// volume without a bin (`MODLAB_RECYCLE_NOBIN_FILE` as in the other
    /// trial). Before the fix the shell answered « introuvable » (`Failed`);
    /// now it finds the file and the veto answers `CannotRecycle`. The file
    /// stays. Changes the process directory: run alone
    /// (`-- --ignored --test-threads=1`).
    #[test]
    #[ignore = "needs a throwaway file on a volume without a recycle bin"]
    fn trial_a_relative_path_is_found_by_the_shell() {
        let Ok(file) = std::env::var("MODLAB_RECYCLE_NOBIN_FILE") else {
            return;
        };
        let file = std::path::PathBuf::from(file);
        std::env::set_current_dir(file.parent().unwrap()).unwrap();
        let relative = Path::new(file.file_name().unwrap());
        let recycler = WindowsRecycler::new();
        let result = recycler.recycle(relative);
        assert!(
            matches!(result, Err(RecycleError::CannotRecycle(_))),
            "{result:?}"
        );
        assert!(file.exists());
    }
}

#[cfg(all(test, windows))]
mod preview_trial {
    use super::*;

    /// Read only: what the preview decides for the trash of
    /// `MODLAB_PREVIEW_ROOT` (a data root). Sends and deletes nothing.
    #[test]
    #[ignore = "reads the trash of a data root and prints the preview"]
    fn what_the_preview_decides_for_a_data_root() {
        let Ok(root) = std::env::var("MODLAB_PREVIEW_ROOT") else {
            return;
        };
        let recycler = WindowsRecycler::new();
        let p = modlab_core::trash::preview(Path::new(&root), &recycler).unwrap();
        println!("total = {:?}\ngoing = {:?}", p.total, p.going);
        for b in &p.blocked {
            println!("blocked {} ({} octets) : {:?}", b.name, b.bytes, b.reason);
        }
    }
}
