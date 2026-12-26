// Derived from herdr src/client/hc_native_clipboard/text.rs (Apache-2.0).
//! Safe non-reparse Windows regular-file opening for `CF_HDROP` image drops.

use std::io::Read;
use std::ptr::{null, null_mut};

use image::ImageFormat;
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_NO_RECALL, FILE_OPEN_REPARSE_POINT,
    FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
};
use windows_sys::Win32::Foundation::{
    HANDLE, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_READ_DATA, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FILE_TYPE_DISK, GetFileType,
    QueryDosDeviceW, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::decode::normalize_with_format;
use super::{DecodeFailure, MAX_HDROP_BYTES, PNG_SIGNATURE};

const MAX_FILE_BYTES: usize = 32 * 1024 * 1024;
const DROPFILES_HEADER_LEN: usize = 20;
const SEPARATOR: u16 = b'\\' as u16;

pub(super) fn read_file_image(path: &[u16]) -> Result<Vec<u8>, DecodeFailure> {
    let (mut file, len) = open_regular_file(path).ok_or(DecodeFailure::Invalid)?;
    if len > MAX_FILE_BYTES as u64 {
        return Err(DecodeFailure::TooLarge);
    }
    let mut prefix = [0u8; 8];
    file.read_exact(&mut prefix)
        .map_err(|_| DecodeFailure::Invalid)?;
    let format = if prefix.starts_with(PNG_SIGNATURE) {
        ImageFormat::Png
    } else if prefix.starts_with(b"\xff\xd8\xff") {
        ImageFormat::Jpeg
    } else if prefix.starts_with(b"BM") {
        ImageFormat::Bmp
    } else {
        return Err(DecodeFailure::Invalid);
    };
    let mut bytes = Vec::with_capacity(len as usize + 1);
    bytes.extend_from_slice(&prefix);
    file.take((MAX_FILE_BYTES + 1 - prefix.len()) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| DecodeFailure::Invalid)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(DecodeFailure::TooLarge);
    }
    normalize_with_format(&bytes, format)
}

pub(super) fn single_wide_path(bytes: &[u8]) -> Option<Vec<u16>> {
    if !(DROPFILES_HEADER_LEN..=MAX_HDROP_BYTES).contains(&bytes.len()) {
        return None;
    }
    let offset = u32::from_le_bytes(bytes[..4].try_into().ok()?) as usize;
    if offset < DROPFILES_HEADER_LEN || offset % 2 != 0 || bytes[16..20] == [0; 4] {
        return None;
    }
    let mut units = bytes
        .get(offset..)?
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
    let path: Vec<u16> = units.by_ref().take_while(|unit| *unit != 0).collect();
    if path.is_empty() || units.next() != Some(0) {
        return None;
    }
    Some(path)
}

fn local_components(path: &[u16]) -> Option<(u8, impl Iterator<Item = &[u16]> + Clone)> {
    let [drive, 58, SEPARATOR, rest @ ..] = path else {
        return None;
    };
    let drive = u8::try_from(*drive).ok()?.to_ascii_uppercase();
    if !drive.is_ascii_uppercase() {
        return None;
    }
    let components = rest.split(|unit| *unit == SEPARATOR);
    if !components.clone().all(valid_component) || components.clone().count() > 128 {
        return None;
    }
    Some((drive, components))
}

fn valid_component(component: &[u16]) -> bool {
    if component.len() > 255
        || matches!(component.last(), None | Some(32 | 46))
        || component
            .iter()
            .any(|&unit| matches!(unit, 0..=31 | 34 | 42 | 47 | 58 | 60 | 62 | 63 | 124))
    {
        return false;
    }
    let stem = component.split(|unit| *unit == 46).next().unwrap_or(&[]);
    let stem_end = stem
        .iter()
        .rposition(|&unit| unit != 32)
        .map_or(0, |end| end + 1);
    let stem = &stem[..stem_end];
    let matches_ascii = |candidate: &[u8]| {
        stem.iter()
            .copied()
            .map(ascii_upper)
            .eq(candidate.iter().copied().map(u16::from))
    };
    if [
        b"CON".as_slice(),
        b"PRN".as_slice(),
        b"AUX".as_slice(),
        b"NUL",
        b"CONIN$",
        b"CONOUT$",
    ]
    .into_iter()
    .any(matches_ascii)
    {
        return false;
    }
    !matches!(
        stem,
        [a, b, c, 48..=57 | 0xb9 | 0xb2 | 0xb3]
            if [ascii_upper(*a), ascii_upper(*b), ascii_upper(*c)] == [67, 79, 77]
                || [ascii_upper(*a), ascii_upper(*b), ascii_upper(*c)] == [76, 80, 84]
    )
}

fn ascii_upper(unit: u16) -> u16 {
    if (97..=122).contains(&unit) {
        unit - 32
    } else {
        unit
    }
}

fn volume_root(drive: u8, targets: &mut [u16; 1024]) -> Option<&[u16]> {
    let dos_device = [u16::from(drive), b':' as u16, 0];
    let len = unsafe {
        QueryDosDeviceW(
            dos_device.as_ptr(),
            targets.as_mut_ptr(),
            targets.len() as u32,
        )
    };
    let end = targets
        .get(..len as usize)?
        .iter()
        .position(|&unit| unit == 0)?;
    let target = &targets[..end];
    let prefix = b"\\Device\\HarddiskVolume";
    let (base, digits) = target.split_at_checked(prefix.len())?;
    if !base
        .iter()
        .copied()
        .eq(prefix.iter().copied().map(u16::from))
        || digits.is_empty()
        || !digits.iter().all(|unit| (48..=57).contains(unit))
    {
        return None;
    }
    targets[end] = SEPARATOR;
    Some(&targets[..=end])
}

fn open_regular_file(path: &[u16]) -> Option<(std::fs::File, u64)> {
    use std::os::windows::io::AsRawHandle;
    let (drive, components) = local_components(path)?;
    let mut volume = [0u16; 1024];
    let root = volume_root(drive, &mut volume)?;
    let (mut parent, _) = open_component(null_mut(), root, true)?;
    let mut components = components.peekable();
    while let Some(component) = components.next() {
        let directory = components.peek().is_some();
        let (file, len) = open_component(parent.as_raw_handle(), component, directory)?;
        if !directory {
            return Some((file, len));
        }
        parent = file;
    }
    None
}

fn open_component(parent: HANDLE, name: &[u16], directory: bool) -> Option<(std::fs::File, u64)> {
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::FromRawHandle;
    let length = u16::try_from(std::mem::size_of_val(name)).ok()?;
    let name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: name.as_ptr().cast_mut(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent,
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        ..Default::default()
    };
    let mut handle = null_mut();
    let mut status = IO_STATUS_BLOCK::default();
    let (access, options, share) = if directory {
        (FILE_TRAVERSE, 0, FILE_SHARE_READ | FILE_SHARE_WRITE)
    } else {
        (FILE_READ_DATA, FILE_NON_DIRECTORY_FILE, FILE_SHARE_READ)
    };
    let result = unsafe {
        NtCreateFile(
            &mut handle,
            access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attributes,
            &mut status,
            null(),
            0,
            share,
            FILE_OPEN,
            options | FILE_OPEN_REPARSE_POINT | FILE_OPEN_NO_RECALL | FILE_SYNCHRONOUS_IO_NONALERT,
            null(),
            0,
        )
    };
    if result < 0 || handle.is_null() {
        return None;
    }
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return None;
    }
    let metadata = file.metadata().ok()?;
    let excluded = FILE_ATTRIBUTE_REPARSE_POINT
        | FILE_ATTRIBUTE_DEVICE
        | FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_RECALL_ON_OPEN
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    if metadata.file_attributes() & excluded != 0 || metadata.is_dir() != directory {
        return None;
    }
    Some((file, metadata.len()))
}
