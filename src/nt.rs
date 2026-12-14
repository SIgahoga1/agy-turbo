//! Minimal, strictly-checked Windows NT Native API (`ntdll.dll`) & `kernel32.dll` bindings.
//! Zero-alloc callback directory enumeration with `EaSize` ReparseTag & `ChangeTime`,
//! NUL-safe stack wide-string conversion, POSIX `FileRenameInformationEx` atomic replace,
//! suspended-attach Job Object process-tree guard, and shared parallel NT directory walker.

#![allow(non_snake_case, non_camel_case_types)]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::{c_char, c_void, OsStr, OsString};
use std::io;
use std::mem::{offset_of, size_of, zeroed};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::ptr;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

pub type Handle = *mut c_void;
type NtStatus = i32;

const STATUS_NO_MORE_FILES: NtStatus = 0x8000_0006u32 as i32;
const STATUS_NO_SUCH_FILE: NtStatus = 0xC000_000Fu32 as i32;
const STATUS_INVALID_INFO_CLASS: NtStatus = 0xC000_0003u32 as i32;
const STATUS_INVALID_PARAMETER: NtStatus = 0xC000_000Du32 as i32;
const STATUS_SHARING_VIOLATION: NtStatus = 0xC000_0043u32 as i32;
const STATUS_NOT_SUPPORTED: NtStatus = 0xC000_00BBu32 as i32;
const OBJ_CASE_INSENSITIVE: u32 = 0x40;
pub const DELETE: u32 = 0x0001_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;
pub const FILE_LIST_DIRECTORY: u32 = 0x01;
pub const FILE_TRAVERSE: u32 = 0x20;
pub const FILE_READ_ATTRIBUTES: u32 = 0x80;
const DIR_OPEN_BASE: u32 = 0x01 | 0x20 | 0x4000; // DIRECTORY_FILE | SYNCHRONOUS_IO_NONALERT | BACKUP_INTENT
const FILE_OPEN_REPARSE: u32 = 0x0020_0000;
const FILE_NON_DIR_BASE: u32 = 0x40 | 0x20 | 0x4000; // NON_DIRECTORY_FILE | SYNCHRONOUS_IO_NONALERT | BACKUP_INTENT
const FILE_NON_DIR_REPARSE: u32 = 0x40 | 0x4000 | FILE_OPEN_REPARSE;
pub const FILE_ATTR_READONLY: u32 = 0x01;
pub const FILE_ATTR_DIR: u32 = 0x10;
pub const FILE_ATTR_REPARSE: u32 = 0x0400;
pub const REPARSE_TAG_NAME_SURROGATE_BIT: u32 = 0x2000_0000;
const POSIX_DEL_FLAGS: u32 = 0x01 | 0x02 | 0x10;
const POSIX_RENAME_FLAGS: usize = 0x01 | 0x02; // FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS
const JOB_LIMIT_KILL_ON_CLOSE: u32 = 0x0000_2000;
pub const CREATE_SUSPENDED: u32 = 0x0000_0004;
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const DETACHED_PROCESS: u32 = 0x0000_0008;
pub const DIR_BUF_WORDS: usize = (128 * 1024) / size_of::<u64>();

thread_local! { pub static TLS_DIR_BUF: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) }; }

#[repr(C)] struct UNICODE_STRING { Length: u16, MaximumLength: u16, Buffer: *mut u16 }
#[repr(C)] struct OBJECT_ATTRIBUTES {
    Length: u32, RootDirectory: Handle, ObjectName: *const UNICODE_STRING,
    Attributes: u32, SecurityDescriptor: *mut c_void, SecurityQualityOfService: *mut c_void,
}
#[repr(C)] struct IO_STATUS_BLOCK { StatusOrPointer: usize, Information: usize }
#[repr(C)] struct FILE_ID_FULL_DIR_INFORMATION {
    NextEntryOffset: u32, FileIndex: u32, CreationTime: i64, LastAccessTime: i64,
    LastWriteTime: i64, ChangeTime: i64, EndOfFile: i64, AllocationSize: i64,
    FileAttributes: u32, FileNameLength: u32, EaSize: u32, ReservedPad: u32,
    FileId: i64, FileName: [u16; 1],
}
#[repr(C)] struct FILE_ATTRIBUTE_TAG_INFORMATION { FileAttributes: u32, ReparseTag: u32 }
#[repr(C)] struct FILE_NETWORK_OPEN_INFORMATION {
    CreationTime: i64, LastAccessTime: i64, LastWriteTime: i64, ChangeTime: i64,
    AllocationSize: i64, EndOfFile: i64, FileAttributes: u32, _pad: u32,
}
#[repr(C)] struct FILE_RENAME_INFORMATION_EX {
    Flags: usize, RootDirectory: Handle, FileNameLength: u32, FileName: [u16; 1],
}
#[cfg(target_pointer_width = "64")]
const _: () = assert!(offset_of!(FILE_RENAME_INFORMATION_EX, FileName) == 20);
#[repr(C)] struct Win32FileAttrData {
    attrs: u32, ctime: [u32; 2], atime: [u32; 2], mtime: [u32; 2], size_hi: u32, size_lo: u32,
}
#[repr(C)] struct ByHandleFileInfo {
    attrs: u32, ctime: [u32; 2], atime: [u32; 2], mtime: [u32; 2],
    vol_serial: u32, size_hi: u32, size_lo: u32, n_links: u32, idx_hi: u32, idx_lo: u32,
}
#[repr(C)] struct JobBasicLimit {
    user_time: i64, job_time: i64, limit_flags: u32, min_ws: usize, max_ws: usize,
    active_limit: u32, affinity: usize, prio: u32, sched: u32,
}
#[repr(C)] struct JobExtendedLimit {
    basic: JobBasicLimit, io: [u64; 6], proc_mem: usize, job_mem: usize, peak_proc: usize, peak_job: usize,
}

type FnNtCreateFile = unsafe extern "system" fn(*mut Handle, u32, *mut OBJECT_ATTRIBUTES, *mut IO_STATUS_BLOCK, *const i64, u32, u32, u32, u32, *mut c_void, u32) -> NtStatus;
type FnNtQueryDirEx = unsafe extern "system" fn(Handle, Handle, *mut c_void, *mut c_void, *mut IO_STATUS_BLOCK, *mut c_void, u32, u32, u32, *const UNICODE_STRING) -> NtStatus;
type FnNtQueryDir = unsafe extern "system" fn(Handle, Handle, *mut c_void, *mut c_void, *mut IO_STATUS_BLOCK, *mut c_void, u32, u32, u8, *const UNICODE_STRING, u8) -> NtStatus;
type FnNtQueryInfo = unsafe extern "system" fn(Handle, *mut IO_STATUS_BLOCK, *mut c_void, u32, u32) -> NtStatus;
type FnNtQueryFullAttrs = unsafe extern "system" fn(*mut OBJECT_ATTRIBUTES, *mut FILE_NETWORK_OPEN_INFORMATION) -> NtStatus;
type FnNtSetInfo = unsafe extern "system" fn(Handle, *mut IO_STATUS_BLOCK, *const c_void, u32, u32) -> NtStatus;
type FnNtResumeProcess = unsafe extern "system" fn(Handle) -> NtStatus;
type FnNtClose = unsafe extern "system" fn(Handle) -> NtStatus;
type FnRtlDosToNt = unsafe extern "system" fn(*const u16, *mut UNICODE_STRING, *mut *mut u16, *mut c_void) -> NtStatus;
type FnRtlFreeUstr = unsafe extern "system" fn(*mut UNICODE_STRING);
type FnRtlStatusToDos = unsafe extern "system" fn(NtStatus) -> u32;

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Handle;
    fn GetProcAddress(module: Handle, proc: *const c_char) -> *const c_void;
    fn SetErrorMode(mode: u32) -> u32;
    fn CreateHardLinkW(dst: *const u16, src: *const u16, sa: *mut c_void) -> i32;
    fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
    fn GetFileAttributesExW(name: *const u16, info_level: u32, info: *mut Win32FileAttrData) -> i32;
    fn GetFileInformationByHandle(handle: Handle, info: *mut ByHandleFileInfo) -> i32;
    fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
    fn CreateJobObjectW(sa: *mut c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(job: Handle, class: u32, info: *const c_void, len: u32) -> i32;
    fn AssignProcessToJobObject(job: Handle, proc: Handle) -> i32;
    fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
}

struct NtApi {
    create: FnNtCreateFile,
    query_dir_ex: Option<FnNtQueryDirEx>,
    query_dir: FnNtQueryDir,
    query_info: FnNtQueryInfo,
    query_full_attrs: Option<FnNtQueryFullAttrs>,
    set_info: FnNtSetInfo,
    resume_proc: Option<FnNtResumeProcess>,
    close: FnNtClose,
    dos_to_nt: FnRtlDosToNt,
    free_ustr: FnRtlFreeUstr,
    status_to_dos: FnRtlStatusToDos,
}
unsafe impl Send for NtApi {}
unsafe impl Sync for NtApi {}
static NT_API: OnceLock<NtApi> = OnceLock::new();

fn nt() -> &'static NtApi {
    NT_API.get_or_init(|| {
        let wide: [u16; 10] = [b'n' as u16, b't' as u16, b'd' as u16, b'l' as u16, b'l' as u16, b'.' as u16, b'd' as u16, b'l' as u16, b'l' as u16, 0];
        unsafe {
            let h = GetModuleHandleW(wide.as_ptr());
            assert!(!h.is_null(), "ntdll.dll missing");
            macro_rules! sym {
                ($c:literal, $t:ty) => {{
                    let p = GetProcAddress(h, $c.as_ptr());
                    assert!(!p.is_null(), "missing ntdll export");
                    std::mem::transmute::<*const c_void, $t>(p)
                }};
            }
            macro_rules! opt_sym {
                ($c:literal, $t:ty) => {{
                    let p = GetProcAddress(h, $c.as_ptr());
                    (!p.is_null()).then(|| std::mem::transmute::<*const c_void, $t>(p))
                }};
            }
            NtApi {
                create: sym!(c"NtCreateFile", FnNtCreateFile),
                query_dir_ex: opt_sym!(c"NtQueryDirectoryFileEx", FnNtQueryDirEx),
                query_dir: sym!(c"NtQueryDirectoryFile", FnNtQueryDir),
                query_info: sym!(c"NtQueryInformationFile", FnNtQueryInfo),
                query_full_attrs: opt_sym!(c"NtQueryFullAttributesFile", FnNtQueryFullAttrs),
                set_info: sym!(c"NtSetInformationFile", FnNtSetInfo),
                resume_proc: opt_sym!(c"NtResumeProcess", FnNtResumeProcess),
                close: sym!(c"NtClose", FnNtClose),
                dos_to_nt: sym!(c"RtlDosPathNameToNtPathName_U_WithStatus", FnRtlDosToNt),
                free_ustr: sym!(c"RtlFreeUnicodeString", FnRtlFreeUstr),
                status_to_dos: sym!(c"RtlNtStatusToDosError", FnRtlStatusToDos),
            }
        }
    })
}

pub fn suppress_error_dialogs() { unsafe { SetErrorMode(0x8003); } }
#[inline] pub fn has_nt_resume() -> bool { nt().resume_proc.is_some() }
#[inline] pub fn resume_process(proc_handle: Handle) -> bool {
    nt().resume_proc.is_some_and(|f| unsafe { f(proc_handle) >= 0 })
}
#[inline] fn nt_err(st: NtStatus) -> io::Error { io::Error::from_raw_os_error(unsafe { (nt().status_to_dos)(st) } as i32) }
#[inline] pub fn is_reparse_tag_surrogate(attrs: u32, tag: u32) -> bool {
    (attrs & FILE_ATTR_REPARSE) != 0 && (tag & REPARSE_TAG_NAME_SURROGATE_BIT) != 0
}
#[inline] pub fn combine_sig(mtime: i64, ctime: i64) -> u64 {
    (mtime as u64) ^ (ctime as u64).rotate_left(17)
}

#[inline]
pub fn try_with_wide<R>(s: &OsStr, f: impl FnOnce(*const u16) -> R) -> io::Result<R> {
    let mut stack = [0u16; 512];
    let mut n = 0usize;
    let mut it = s.encode_wide();
    for u in it.by_ref() {
        if u == 0 { return Err(io::Error::new(io::ErrorKind::InvalidInput, "path contains embedded NUL")); }
        if n < 511 { stack[n] = u; n += 1; } else {
            let mut heap = Vec::with_capacity(1024);
            heap.extend_from_slice(&stack[..511]);
            heap.push(u);
            for next in it {
                if next == 0 { return Err(io::Error::new(io::ErrorKind::InvalidInput, "path contains embedded NUL")); }
                heap.push(next);
            }
            heap.push(0);
            return Ok(f(heap.as_ptr()));
        }
    }
    stack[n] = 0;
    Ok(f(stack.as_ptr()))
}

pub struct OwnedHandle(Handle);
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}
impl OwnedHandle { #[inline] pub fn raw(&self) -> Handle { self.0 } }
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != (-1isize as Handle) { unsafe { (nt().close)(self.0) }; }
    }
}

struct OwnedUstr(UNICODE_STRING);
impl Drop for OwnedUstr {
    fn drop(&mut self) { if !self.0.Buffer.is_null() { unsafe { (nt().free_ustr)(&mut self.0) }; } }
}

fn dos_to_nt(path: &Path) -> io::Result<OwnedUstr> {
    try_with_wide(path.as_os_str(), |w| {
        let mut u: UNICODE_STRING = unsafe { zeroed() };
        let st = unsafe { (nt().dos_to_nt)(w, &mut u, ptr::null_mut(), ptr::null_mut()) };
        if st < 0 { Err(nt_err(st)) } else { Ok(OwnedUstr(u)) }
    })?
}

fn checked_ustr(utf16: &[u16]) -> io::Result<UNICODE_STRING> {
    if utf16.contains(&0) { return Err(io::Error::new(io::ErrorKind::InvalidInput, "path component contains NUL")); }
    let len = u16::try_from(utf16.len().saturating_mul(2))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path component exceeds u16"))?;
    Ok(UNICODE_STRING { Length: len, MaximumLength: len, Buffer: utf16.as_ptr() as *mut u16 })
}

fn nt_open(root: Handle, ustr: &UNICODE_STRING, access: u32, opts: u32) -> io::Result<OwnedHandle> {
    let mut oa = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32, RootDirectory: root, ObjectName: ustr,
        Attributes: OBJ_CASE_INSENSITIVE, SecurityDescriptor: ptr::null_mut(), SecurityQualityOfService: ptr::null_mut(),
    };
    let mut iosb = IO_STATUS_BLOCK { StatusOrPointer: 0, Information: 0 };
    let mut h: Handle = ptr::null_mut();
    let st = unsafe { (nt().create)(&mut h, access, &mut oa, &mut iosb, ptr::null(), 0x80, 0x07, 0x01, opts, ptr::null_mut(), 0) };
    if st < 0 { Err(nt_err(st)) } else { Ok(OwnedHandle(h)) }
}

pub fn query_attr_tag(handle: Handle) -> io::Result<(u32, u32)> {
    let mut iosb = IO_STATUS_BLOCK { StatusOrPointer: 0, Information: 0 };
    let mut info = FILE_ATTRIBUTE_TAG_INFORMATION { FileAttributes: 0, ReparseTag: 0 };
    let st = unsafe {
        (nt().query_info)(handle, &mut iosb, &mut info as *mut _ as *mut c_void, size_of::<FILE_ATTRIBUTE_TAG_INFORMATION>() as u32, 35)
    };
    if st < 0 { Err(nt_err(st)) } else { Ok((info.FileAttributes, info.ReparseTag)) }
}

pub fn open_for_inspect(path: &Path) -> io::Result<OwnedHandle> {
    let u = dos_to_nt(path)?;
    nt_open(ptr::null_mut(), &u.0, FILE_READ_ATTRIBUTES | SYNCHRONIZE, 0x20 | 0x4000 | FILE_OPEN_REPARSE)
}

pub fn open_for_delete(path: &Path, is_dir: bool, is_name_surrogate: bool, follow_reparse: bool) -> io::Result<OwnedHandle> {
    let u = dos_to_nt(path)?;
    let (access, opts) = if is_name_surrogate || !is_dir {
        let base = if is_dir { DIR_OPEN_BASE } else { FILE_NON_DIR_BASE };
        (DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE, base | FILE_OPEN_REPARSE)
    } else {
        let rep = if follow_reparse { 0 } else { FILE_OPEN_REPARSE };
        (FILE_LIST_DIRECTORY | FILE_TRAVERSE | DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE, DIR_OPEN_BASE | rep)
    };
    nt_open(ptr::null_mut(), &u.0, access, opts)
}

pub fn open_dir(path: &Path, access: u32, follow_reparse: bool) -> io::Result<OwnedHandle> {
    let u = dos_to_nt(path)?;
    nt_open(ptr::null_mut(), &u.0, access | SYNCHRONIZE, DIR_OPEN_BASE | if follow_reparse { 0 } else { FILE_OPEN_REPARSE })
}

pub fn open_dir_relative(parent: Handle, utf16: &[u16], access: u32, follow_reparse: bool) -> io::Result<OwnedHandle> {
    let rep = if follow_reparse { 0 } else { FILE_OPEN_REPARSE };
    nt_open(parent, &checked_ustr(utf16)?, access | SYNCHRONIZE, DIR_OPEN_BASE | rep)
}

pub fn mark_delete_posix(handle: Handle) -> io::Result<()> {
    let (mut iosb, flags, del) = (IO_STATUS_BLOCK { StatusOrPointer: 0, Information: 0 }, POSIX_DEL_FLAGS, 1u8);
    let st = unsafe { (nt().set_info)(handle, &mut iosb, &flags as *const u32 as *const c_void, 4, 64) };
    if st >= 0 { return Ok(()); }
    let st2 = unsafe { (nt().set_info)(handle, &mut iosb, &del as *const u8 as *const c_void, 1, 13) };
    if st2 < 0 { Err(nt_err(st2)) } else { Ok(()) }
}

pub fn delete_relative_posix(parent: Handle, utf16: &[u16], is_dir: bool) -> io::Result<()> {
    let opts = if is_dir { 0x01 | 0x4000 | FILE_OPEN_REPARSE } else { FILE_NON_DIR_REPARSE };
    mark_delete_posix(nt_open(parent, &checked_ustr(utf16)?, DELETE, opts)?.raw())
}

pub fn delete_path_posix(path: &Path, is_dir: bool) -> io::Result<()> {
    let opts = if is_dir { 0x01 | 0x4000 | FILE_OPEN_REPARSE } else { FILE_NON_DIR_REPARSE };
    mark_delete_posix(nt_open(ptr::null_mut(), &dos_to_nt(path)?.0, DELETE, opts)?.raw())
}

pub fn same_file_id(a: &Path, b: &Path) -> Option<bool> {
    let ha = nt_open(ptr::null_mut(), &dos_to_nt(a).ok()?.0, FILE_READ_ATTRIBUTES | SYNCHRONIZE, FILE_NON_DIR_BASE | FILE_OPEN_REPARSE).ok()?;
    let hb = nt_open(ptr::null_mut(), &dos_to_nt(b).ok()?.0, FILE_READ_ATTRIBUTES | SYNCHRONIZE, FILE_NON_DIR_BASE | FILE_OPEN_REPARSE).ok()?;
    let (mut ia, mut ib): (ByHandleFileInfo, ByHandleFileInfo) = unsafe { (zeroed(), zeroed()) };
    if unsafe { GetFileInformationByHandle(ha.raw(), &mut ia) == 0 || GetFileInformationByHandle(hb.raw(), &mut ib) == 0 } {
        return None;
    }
    Some(ia.vol_serial == ib.vol_serial && ia.idx_hi == ib.idx_hi && ia.idx_lo == ib.idx_lo)
}

pub struct DirEntryRef<'a> {
    pub name_utf16: &'a [u16],
    pub size: u64,
    pub alloc_size: u64,
    pub last_write_time: i64,
    pub change_time: i64,
    pub attributes: u32,
    pub reparse_tag: u32,
}
impl DirEntryRef<'_> {
    #[inline] pub fn is_dir(&self) -> bool { (self.attributes & FILE_ATTR_DIR) != 0 }
    #[inline] pub fn is_reparse(&self) -> bool { (self.attributes & FILE_ATTR_REPARSE) != 0 }
    #[inline] pub fn is_name_surrogate(&self) -> bool { is_reparse_tag_surrogate(self.attributes, self.reparse_tag) }
    #[inline] pub fn sig(&self) -> u64 { combine_sig(self.last_write_time, self.change_time) }
    #[inline] pub fn name_os(&self) -> OsString { OsString::from_wide(self.name_utf16) }
}

/// Zero-allocation callback directory enumerator over 8-byte aligned NT buffer.
pub fn for_each_dir_entry<F: FnMut(&DirEntryRef<'_>) -> bool>(
    dir_handle: Handle, buf: &mut Vec<u64>, mut cb: F,
) -> io::Result<()> {
    if buf.len() < DIR_BUF_WORDS { buf.resize(DIR_BUF_WORDS, 0); }
    let (byte_cap, header_min) = (buf.len() * size_of::<u64>(), offset_of!(FILE_ID_FULL_DIR_INFORMATION, FileName));
    let (mut first, mut unaligned) = (true, Vec::new());
    loop {
        let mut iosb = IO_STATUS_BLOCK { StatusOrPointer: 0, Information: 0 };
        let st = match nt().query_dir_ex {
            Some(qex) => unsafe {
                qex(dir_handle, ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), &mut iosb,
                    buf.as_mut_ptr() as *mut c_void, byte_cap as u32, 38, u32::from(first), ptr::null())
            },
            None => unsafe {
                (nt().query_dir)(dir_handle, ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), &mut iosb,
                    buf.as_mut_ptr() as *mut c_void, byte_cap as u32, 38, 0, ptr::null(), u8::from(first))
            },
        };
        first = false;
        if st == STATUS_NO_MORE_FILES || st == STATUS_NO_SUCH_FILE { break; }
        if st < 0 { return Err(nt_err(st)); }

        let valid = iosb.Information.min(byte_cap);
        let base = buf.as_ptr() as *const u8;
        let mut off = 0usize;
        while valid.saturating_sub(off) >= header_min {
            let (next_off, mtime, ctime, eof, alloc, attrs, name_b, ea_size) = unsafe {
                let p = base.add(off) as *const FILE_ID_FULL_DIR_INFORMATION;
                (
                    ptr::addr_of!((*p).NextEntryOffset).read_unaligned(),
                    ptr::addr_of!((*p).LastWriteTime).read_unaligned(),
                    ptr::addr_of!((*p).ChangeTime).read_unaligned(),
                    ptr::addr_of!((*p).EndOfFile).read_unaligned(),
                    ptr::addr_of!((*p).AllocationSize).read_unaligned(),
                    ptr::addr_of!((*p).FileAttributes).read_unaligned(),
                    ptr::addr_of!((*p).FileNameLength).read_unaligned() as usize,
                    ptr::addr_of!((*p).EaSize).read_unaligned(),
                )
            };
            let ns = off + header_min;
            if ns.saturating_add(name_b) <= valid && name_b % 2 == 0 {
                let chars = name_b / 2;
                let np = unsafe { base.add(ns) };
                let name_utf16: &[u16] = if (np as usize) & 1 == 0 {
                    unsafe { std::slice::from_raw_parts(np as *const u16, chars) }
                } else {
                    unaligned.clear();
                    unaligned.reserve(chars);
                    for i in 0..chars { unaligned.push(unsafe { ptr::read_unaligned(np.add(i * 2) as *const u16) }); }
                    &unaligned
                };
                let is_dot = (attrs & FILE_ATTR_DIR) != 0
                    && ((chars == 1 && name_utf16[0] == b'.' as u16)
                        || (chars == 2 && name_utf16[0] == b'.' as u16 && name_utf16[1] == b'.' as u16));
                let reparse_tag = if (attrs & FILE_ATTR_REPARSE) != 0 { ea_size } else { 0 };
                if !is_dot && !cb(&DirEntryRef {
                    name_utf16, size: eof.max(0) as u64, alloc_size: alloc.max(0) as u64,
                    last_write_time: mtime, change_time: ctime, attributes: attrs, reparse_tag,
                }) {
                    return Ok(());
                }
            }
            if next_off == 0 { break; }
            let Some(next) = off.checked_add(next_off as usize) else { break; };
            off = next;
        }
    }
    Ok(())
}

/// Shared parallel NT directory walker with zero-spawn fast-path for leaf dirs.
pub fn walk_dirs_parallel<Item, Acc, F>(root_item: Item, max_threads: usize, mut init_acc: impl FnMut() -> Acc + Send + Sync, visit: F) -> Vec<Acc>
where
    Item: Send,
    Acc: Send,
    F: Fn(Item, &mut Vec<u64>, &mut Acc, &mut Vec<Item>) + Sync,
{
    let mut first_acc = init_acc();
    let mut subdirs = Vec::new();
    TLS_DIR_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        visit(root_item, &mut buf, &mut first_acc, &mut subdirs);
        if max_threads <= 1 && !subdirs.is_empty() {
            let mut q = VecDeque::from(std::mem::take(&mut subdirs));
            let mut next = Vec::new();
            while let Some(it) = q.pop_front() {
                visit(it, &mut buf, &mut first_acc, &mut next);
                q.extend(next.drain(..));
            }
        }
    });
    if subdirs.is_empty() { return vec![first_acc]; }

    let workers = max_threads.max(1);
    let in_flight = subdirs.len();
    let state = Arc::new((Mutex::new((VecDeque::from(subdirs), in_flight)), Condvar::new()));
    let mut out = vec![first_acc];
    let rest: Vec<Acc> = thread::scope(|s| {
        let hs: Vec<_> = (0..workers).map(|_| {
            let (st, v_ref) = (&state, &visit);
            let mut acc = init_acc();
            s.spawn(move || {
                let mut buf = vec![0u64; DIR_BUF_WORDS];
                let mut next = Vec::new();
                let (lock, cv) = &**st;
                loop {
                    let item = {
                        let mut g = lock.lock().unwrap_or_else(|p| p.into_inner());
                        loop {
                            if let Some(it) = g.0.pop_front() { break it; }
                            if g.1 == 0 { return acc; }
                            g = cv.wait(g).unwrap_or_else(|p| p.into_inner());
                        }
                    };
                    v_ref(item, &mut buf, &mut acc, &mut next);
                    let mut g = lock.lock().unwrap_or_else(|p| p.into_inner());
                    let added = next.len();
                    g.0.extend(next.drain(..));
                    g.1 = g.1 - 1 + added;
                    if g.1 == 0 || added > 1 { cv.notify_all(); } else if added == 1 { cv.notify_one(); }
                }
            })
        }).collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    out.extend(rest);
    out
}

pub fn create_hard_link(dst: &Path, src: &Path) -> io::Result<()> {
    try_with_wide(dst.as_os_str(), |dw| {
        try_with_wide(src.as_os_str(), |sw| {
            if unsafe { CreateHardLinkW(dw, sw, ptr::null_mut()) } == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
        })
    })??
}

fn try_rename_posix(tmp: &Path, dst_nt: &UNICODE_STRING) -> Result<(), NtStatus> {
    let tmp_nt = dos_to_nt(tmp).map_err(|_| STATUS_INVALID_PARAMETER)?;
    let h = nt_open(ptr::null_mut(), &tmp_nt.0, DELETE | SYNCHRONIZE, FILE_NON_DIR_BASE | FILE_OPEN_REPARSE)
        .map_err(|e| match e.raw_os_error() {
            Some(32) | Some(33) => STATUS_SHARING_VIOLATION,
            _ => STATUS_INVALID_PARAMETER,
        })?;
    let name_bytes = dst_nt.Length as usize;
    let hdr_off = offset_of!(FILE_RENAME_INFORMATION_EX, FileName);
    let total_bytes = (hdr_off + name_bytes).max(size_of::<FILE_RENAME_INFORMATION_EX>());
    let mut buf = vec![0u64; total_bytes.div_ceil(size_of::<u64>())];
    unsafe {
        let p = buf.as_mut_ptr() as *mut FILE_RENAME_INFORMATION_EX;
        ptr::addr_of_mut!((*p).Flags).write(POSIX_RENAME_FLAGS);
        ptr::addr_of_mut!((*p).RootDirectory).write(ptr::null_mut());
        ptr::addr_of_mut!((*p).FileNameLength).write(name_bytes as u32);
        if name_bytes > 0 {
            ptr::copy_nonoverlapping(dst_nt.Buffer as *const u8, (buf.as_mut_ptr() as *mut u8).add(hdr_off), name_bytes);
        }
    }
    let mut iosb = IO_STATUS_BLOCK { StatusOrPointer: 0, Information: 0 };
    let st = unsafe { (nt().set_info)(h.raw(), &mut iosb, buf.as_ptr() as *const c_void, total_bytes as u32, 65) };
    if st >= 0 { Ok(()) } else { Err(st) }
}

/// Atomic file replacement using POSIX `FileRenameInformationEx` (succeeds even while IDE/LSP/AV holds `dst` open
/// with shared read/write/delete, supports >260 chars, and preserves read-only file protection), with fallback to
/// `MoveFileExW` on non-NTFS filesystems and bounded 3x retry for transient sharing locks.
pub fn atomic_replace_file(tmp: &Path, dst: &Path) -> io::Result<()> {
    let dst_nt = dos_to_nt(dst)?;
    const BACKOFF_MS: [u64; 3] = [5, 15, 35];
    let mut delays = BACKOFF_MS.iter().copied();
    loop {
        let res = match try_rename_posix(tmp, &dst_nt.0) {
            Ok(()) => Ok(()),
            Err(STATUS_INVALID_INFO_CLASS | STATUS_NOT_SUPPORTED | STATUS_INVALID_PARAMETER) => {
                try_with_wide(tmp.as_os_str(), |tw| {
                    try_with_wide(dst.as_os_str(), |dw| {
                        if unsafe { MoveFileExW(tw, dw, 0x01) } == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
                    })
                })??
            }
            Err(st) => Err(nt_err(st)),
        };
        match res {
            Ok(()) => return Ok(()),
            Err(e) if matches!(e.raw_os_error(), Some(32) | Some(33)) => {
                if let Some(ms) = delays.next() {
                    thread::sleep(Duration::from_millis(ms));
                } else {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Fast stat returning `(FileAttributes, size_bytes, combined_mtime_ctime_sig)`.
/// Uses `NtQueryFullAttributesFile` (>260 char support + `ChangeTime`), and resolves target stats for file symlinks.
pub fn fast_file_stat(path: &Path) -> Option<(u32, u64, u64)> {
    if let Some(qfa) = nt().query_full_attrs {
        let u = dos_to_nt(path).ok()?;
        let mut oa = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32, RootDirectory: ptr::null_mut(), ObjectName: &u.0,
            Attributes: OBJ_CASE_INSENSITIVE, SecurityDescriptor: ptr::null_mut(), SecurityQualityOfService: ptr::null_mut(),
        };
        let mut info: FILE_NETWORK_OPEN_INFORMATION = unsafe { zeroed() };
        if unsafe { qfa(&mut oa, &mut info) } < 0 { return None; }
        let attrs = info.FileAttributes;
        if (attrs & FILE_ATTR_REPARSE) != 0 && (attrs & FILE_ATTR_DIR) == 0 {
            if let Ok(h) = nt_open(ptr::null_mut(), &u.0, FILE_READ_ATTRIBUTES | SYNCHRONIZE, FILE_NON_DIR_BASE) {
                let mut iosb = IO_STATUS_BLOCK { StatusOrPointer: 0, Information: 0 };
                let mut tinfo: FILE_NETWORK_OPEN_INFORMATION = unsafe { zeroed() };
                if unsafe {
                    (nt().query_info)(h.raw(), &mut iosb, &mut tinfo as *mut _ as *mut c_void, size_of::<FILE_NETWORK_OPEN_INFORMATION>() as u32, 34)
                } >= 0 {
                    return Some((attrs, tinfo.EndOfFile.max(0) as u64, combine_sig(tinfo.LastWriteTime, tinfo.ChangeTime)));
                }
            }
        }
        return Some((attrs, info.EndOfFile.max(0) as u64, combine_sig(info.LastWriteTime, info.ChangeTime)));
    }
    try_with_wide(path.as_os_str(), |w| {
        let mut d: Win32FileAttrData = unsafe { zeroed() };
        if unsafe { GetFileAttributesExW(w, 0, &mut d) } == 0 { return None; }
        let mt = (((d.mtime[1] as u64) << 32) | (d.mtime[0] as u64)) as i64;
        Some((d.attrs, ((d.size_hi as u64) << 32) | (d.size_lo as u64), combine_sig(mt, mt)))
    }).ok().flatten()
}

#[inline] pub fn fast_file_sig(path: &Path) -> Option<(u64, u64)> { fast_file_stat(path).map(|(_, sz, sig)| (sz, sig)) }
#[inline] pub fn wait_handle_timeout(handle: Handle, timeout_ms: u32) -> bool { unsafe { WaitForSingleObject(handle, timeout_ms) == 0 } }

pub struct JobGuard(Handle);
impl JobGuard {
    pub fn attach(proc_handle: Handle) -> Option<Self> {
        let h = unsafe { CreateJobObjectW(ptr::null_mut(), ptr::null()) };
        if h.is_null() { return None; }
        let mut info: JobExtendedLimit = unsafe { zeroed() };
        info.basic.limit_flags = JOB_LIMIT_KILL_ON_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(h, 9, &info as *const _ as *const c_void, size_of::<JobExtendedLimit>() as u32) != 0
                && AssignProcessToJobObject(h, proc_handle) != 0
        };
        if ok { Some(Self(h)) } else { unsafe { CloseHandle(h) }; None }
    }
    pub fn terminate(&self) { unsafe { TerminateJobObject(self.0, 1); } }
}
impl Drop for JobGuard {
    fn drop(&mut self) { unsafe { CloseHandle(self.0); } }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reparse_tag_name_surrogate_classification() {
        assert!(is_reparse_tag_surrogate(FILE_ATTR_REPARSE, 0xA000_0003)); // mount/junction
        assert!(is_reparse_tag_surrogate(FILE_ATTR_REPARSE, 0xA000_000C)); // symlink
        assert!(is_reparse_tag_surrogate(FILE_ATTR_REPARSE, 0xA000_001D)); // WSL LX symlink
        assert!(!is_reparse_tag_surrogate(FILE_ATTR_REPARSE, 0x9000_001A)); // OneDrive Cloud Files
        assert!(!is_reparse_tag_surrogate(FILE_ATTR_REPARSE, 0x9000_001C)); // ProjFS
        assert!(!is_reparse_tag_surrogate(FILE_ATTR_REPARSE, 0x8000_0017)); // WOF
        assert!(!is_reparse_tag_surrogate(0, 0xA000_0003)); // attr bit not set
    }
}
