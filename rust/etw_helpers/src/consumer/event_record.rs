use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::borrow::ToOwned;
use std::fmt;
use std::ptr::NonNull;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::System::Diagnostics::Etw::{
    ETW_BUFFER_CONTEXT, EVENT_HEADER, EVENT_HEADER_EXTENDED_DATA_ITEM,
    EVENT_HEADER_FLAG_EXTENDED_INFO, EVENT_RECORD,
};
use windows_sys::core::GUID;

/// An ETW event, either borrowed from the ETW callback or deep-copied into owned storage.
///
/// Events are immutable and can be sent to and shared between threads, for as long as `'a` allows.
pub struct EventRecord<'a>(EventRecordInner<'a>);

// SAFETY: `EVENT_RECORD` isn't `Send` or `Sync` because it holds raw pointers. For a borrowed event,
// the constructors require everything they point to to stay valid and unmodified for `'a`, whichever
// thread reads it. An owned event owns everything they point to. Neither is ever written through them.
unsafe impl Send for EventRecord<'_> {}
unsafe impl Sync for EventRecord<'_> {}

enum EventRecordInner<'a> {
    /// A deep copy of an event; see [`EventRecord::into_owned`] and
    /// [`EventRecord::from_serialized`].
    Owned(EventRecordOwned),
    /// An event borrowed from the ETW callback.
    Raw(&'a EVENT_RECORD),
}

/// A deep copy of an ETW event that does not borrow from the ETW callback.
///
/// This owns a single allocation holding an `EVENT_RECORD`, followed by everything it points to: the
/// array of extended data items, each item's data, and the user data, all 8-byte aligned. The
/// pointers in it stay valid when this is moved, but not when it's copied, so it isn't `Clone`.
///
/// It's a raw pointer rather than a `Box`, because moving a `Box` asserts unique access to its
/// contents and so invalidates the pointers into it.
struct EventRecordOwned {
    record: NonNull<EVENT_RECORD>,
    // Size of the allocation.
    size: usize,
}

const OWNED_ALIGNMENT: usize = 8;
const _: () = assert!(align_of::<EVENT_RECORD>() <= OWNED_ALIGNMENT);
const _: () = assert!(size_of::<EVENT_RECORD>().is_multiple_of(OWNED_ALIGNMENT));
const _: () = assert!(align_of::<EVENT_HEADER_EXTENDED_DATA_ITEM>() <= OWNED_ALIGNMENT);
const _: () = assert!(size_of::<EVENT_HEADER_EXTENDED_DATA_ITEM>().is_multiple_of(OWNED_ALIGNMENT));

// Serialized layout, compatible with TdhEx1SerializeEventRecord / TdhEx1DeserializeEventRecord
// (TDH_SERIALIZED_EVENT_RECORD in tdhEx1.h). The header structs are copied in their Windows
// in-memory layout, which has no padding and is little-endian on every Windows target.
//
//   u32 Size                    Total length of the serialized event in bytes
//   ETW_BUFFER_CONTEXT          4 bytes
//   EVENT_HEADER                80 bytes
//   Extended data items         Present iff EventHeader.Flags has EVENT_HEADER_FLAG_EXTENDED_INFO.
//                               Each is the first 8 bytes of EVENT_HEADER_EXTENDED_DATA_ITEM:
//                                 u16 Reserved1, u16 ExtType,
//                                 u16 Linkage:1 (another item follows) | Reserved2:15,
//                                 u16 DataSize,
//                               then DataSize bytes of data, zero-padded to a multiple of 8.
//   User data                   The remaining bytes (at most 65535)
#[cfg(target_endian = "big")]
compile_error!("EventRecord serialization assumes a little-endian target");

const SERIALIZED_BUFFER_CONTEXT_OFFSET: usize = size_of::<u32>();
const SERIALIZED_HEADER_OFFSET: usize =
    SERIALIZED_BUFFER_CONTEXT_OFFSET + size_of::<ETW_BUFFER_CONTEXT>();
const SERIALIZED_PREFIX_LEN: usize = SERIALIZED_HEADER_OFFSET + size_of::<EVENT_HEADER>();
const SERIALIZED_HEADER_FLAGS_OFFSET: usize =
    SERIALIZED_HEADER_OFFSET + std::mem::offset_of!(EVENT_HEADER, Flags);
const EXT_ITEM_HEADER_LEN: usize = 4 * size_of::<u16>();
const EXT_ITEM_LINKAGE: u16 = 1;
const EXT_ITEM_ALIGNMENT: usize = 8;

// Copying these as bytes is only sound if they have no padding.
const _: () = assert!(size_of::<EVENT_HEADER>() == 80);
const _: () = assert!(size_of::<ETW_BUFFER_CONTEXT>() == 4);
const _: () = assert!(SERIALIZED_PREFIX_LEN == 88);
const _: () = assert!(size_of::<EventRecord<'_>>() <= 16);

fn struct_bytes<T: Copy>(value: &T) -> &[u8] {
    // SAFETY: only used with the padding-free plain-data ETW structs asserted above
    unsafe { std::slice::from_raw_parts(value as *const T as *const u8, size_of::<T>()) }
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn padded_ext_data_len(data_size: usize) -> usize {
    data_size.next_multiple_of(EXT_ITEM_ALIGNMENT)
}

// Reads a `T` from exactly its bytes, which needn't be aligned.
fn read_struct<T: Copy>(bytes: &[u8]) -> T {
    assert_eq!(bytes.len(), size_of::<T>());
    // SAFETY: only used with the plain-data ETW structs asserted above, for which any bytes are valid
    unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast()) }
}

// The total length of `items`' data, each padded to a multiple of 8 bytes. A `u64`, because it could
// overflow a 32-bit `usize`.
// SAFETY: same buffer-validity contract as `EventRecord::from_ref`.
unsafe fn padded_items_len(items: &[EVENT_HEADER_EXTENDED_DATA_ITEM]) -> u64 {
    items
        .iter()
        .map(|item| padded_ext_data_len(unsafe { item_data(item) }.len()) as u64)
        .sum()
}

// The length of `evt` in `TDH_SERIALIZED_EVENT_RECORD` layout.
// SAFETY: same buffer-validity contract as `EventRecord::from_ref`.
unsafe fn serialized_len(evt: &EVENT_RECORD) -> u32 {
    let items = unsafe { extended_items(evt) };
    let len = (SERIALIZED_PREFIX_LEN + items.len() * EXT_ITEM_HEADER_LEN) as u64
        + unsafe { padded_items_len(items) }
        + unsafe { user_data(evt) }.len() as u64;
    u32::try_from(len).expect("event too large")
}

// Writes `evt` in `TDH_SERIALIZED_EVENT_RECORD` layout into `dst`.
// SAFETY: `dst` must be valid for `total_len` writable bytes (from `serialized_len(evt)`),
// and `evt` must satisfy `EventRecord::from_ref`'s buffer-validity contract.
unsafe fn write_serialized(dst: *mut u8, evt: &EVENT_RECORD, total_len: u32) {
    let raw_exdi = unsafe { extended_items(evt) };
    let user_data = unsafe { user_data(evt) };

    let mut header = evt.EventHeader;
    if raw_exdi.is_empty() {
        header.Flags &= !(EVENT_HEADER_FLAG_EXTENDED_INFO as u16);
    } else {
        header.Flags |= EVENT_HEADER_FLAG_EXTENDED_INFO as u16;
    }

    let mut pos = 0usize;
    unsafe {
        let size_bytes = total_len.to_le_bytes();
        std::ptr::copy_nonoverlapping(size_bytes.as_ptr(), dst.add(pos), size_of::<u32>());
        pos += size_of::<u32>();

        std::ptr::copy_nonoverlapping(
            struct_bytes(&evt.BufferContext).as_ptr(),
            dst.add(pos),
            size_of::<ETW_BUFFER_CONTEXT>(),
        );
        pos += size_of::<ETW_BUFFER_CONTEXT>();

        std::ptr::copy_nonoverlapping(
            struct_bytes(&header).as_ptr(),
            dst.add(pos),
            size_of::<EVENT_HEADER>(),
        );
        pos += size_of::<EVENT_HEADER>();

        for (i, exdi) in raw_exdi.iter().enumerate() {
            let item_data = item_data(exdi);
            let data_size = item_data.len() as u16;
            let flags = if i + 1 < raw_exdi.len() {
                exdi.Anonymous._bitfield | EXT_ITEM_LINKAGE
            } else {
                exdi.Anonymous._bitfield & !EXT_ITEM_LINKAGE
            };
            let mut item_hdr = [0u8; EXT_ITEM_HEADER_LEN];
            item_hdr[0..2].copy_from_slice(&exdi.Reserved1.to_le_bytes());
            item_hdr[2..4].copy_from_slice(&exdi.ExtType.to_le_bytes());
            item_hdr[4..6].copy_from_slice(&flags.to_le_bytes());
            item_hdr[6..8].copy_from_slice(&data_size.to_le_bytes());
            std::ptr::copy_nonoverlapping(item_hdr.as_ptr(), dst.add(pos), EXT_ITEM_HEADER_LEN);
            pos += EXT_ITEM_HEADER_LEN;

            if !item_data.is_empty() {
                std::ptr::copy_nonoverlapping(item_data.as_ptr(), dst.add(pos), item_data.len());
                pos += item_data.len();
            }
            let pad = padded_ext_data_len(item_data.len()) - item_data.len();
            if pad != 0 {
                std::ptr::write_bytes(dst.add(pos), 0, pad);
                pos += pad;
            }
        }

        if !user_data.is_empty() {
            std::ptr::copy_nonoverlapping(user_data.as_ptr(), dst.add(pos), user_data.len());
            pos += user_data.len();
        }
    }
    debug_assert_eq!(pos, total_len as usize);
}

/// Validates serialized bytes, returning the extended data items, which point into `bytes`, and the
/// user data. Applies the same checks as TdhEx1DeserializeEventRecord.
fn parse_serialized(bytes: &[u8]) -> Option<(Vec<EVENT_HEADER_EXTENDED_DATA_ITEM>, &[u8])> {
    let (size, _) = bytes.split_first_chunk()?;
    if u32::from_le_bytes(*size) as usize != bytes.len() {
        return None;
    }
    let mut rest = bytes.get(SERIALIZED_PREFIX_LEN..)?;

    let mut items = Vec::new();
    let header_flags = read_u16(bytes, SERIALIZED_HEADER_FLAGS_OFFSET);
    let mut more_items = header_flags & EVENT_HEADER_FLAG_EXTENDED_INFO as u16 != 0;
    while more_items {
        if items.len() == u16::MAX as usize {
            return None;
        }
        let (header, after_header) = rest.split_at_checked(EXT_ITEM_HEADER_LEN)?;
        let data_size = read_u16(header, 6);
        let (data, after_data) =
            after_header.split_at_checked(padded_ext_data_len(data_size as usize))?;

        let mut item = EVENT_HEADER_EXTENDED_DATA_ITEM {
            Reserved1: read_u16(header, 0),
            ExtType: read_u16(header, 2),
            DataSize: data_size,
            DataPtr: data.as_ptr().expose_provenance() as u64,
            ..Default::default()
        };
        item.Anonymous._bitfield = read_u16(header, 4);
        more_items = read_u16(header, 4) & EXT_ITEM_LINKAGE != 0;
        items.push(item);
        rest = after_data;
    }

    (rest.len() <= u16::MAX as usize).then_some((items, rest))
}

impl<'a> EventRecord<'a> {
    /// Wraps a borrowed `EVENT_RECORD` without copying it.
    ///
    /// # Safety
    ///
    /// All non-null buffers referenced by `evt` (`UserData` for `UserDataLength` bytes,
    /// `ExtendedData` for `ExtendedDataCount` aligned `EVENT_HEADER_EXTENDED_DATA_ITEM`s, and each
    /// item's `DataPtr` for `DataSize` bytes) must be valid, readable, and unmodified for `'a`, from
    /// any thread (`EventRecord` is `Send` and `Sync`).
    pub unsafe fn from_ref(evt: &'a EVENT_RECORD) -> Self {
        EventRecord(EventRecordInner::Raw(evt))
    }

    /// Wraps a raw `EVENT_RECORD` pointer without copying it.
    ///
    /// Returns `E_UNEXPECTED` if `evt` is null or misaligned.
    ///
    /// # Safety
    ///
    /// If non-null and aligned, `evt` must point to a valid `EVENT_RECORD` whose header,
    /// user data and extended data buffers stay valid and unmodified for the caller-chosen lifetime
    /// `'a`, from any thread (`EventRecord` is `Send` and `Sync`).
    pub unsafe fn from_ptr(evt: *const EVENT_RECORD) -> Result<Self, crate::Error> {
        if evt.is_null() || !evt.is_aligned() {
            Err(crate::Error::from_hresult(crate::error::E_UNEXPECTED))
        } else {
            Ok(unsafe { Self::from_ref(&*evt) })
        }
    }

    /// Returns `true` if this event holds a deep-copied owned buffer.
    pub fn is_owned(&self) -> bool {
        matches!(self.0, EventRecordInner::Owned(_))
    }

    /// Returns `true` if this event borrows an `EVENT_RECORD` directly from an ETW buffer.
    pub fn is_borrowed(&self) -> bool {
        matches!(self.0, EventRecordInner::Raw(_))
    }

    /// Returns the event as an `EVENT_RECORD`, for APIs such as `TdhGetEventInformation`.
    ///
    /// The buffers it points to are valid for as long as this event is, and must not be modified.
    /// `UserContext` is not meaningful.
    pub fn as_raw(&self) -> &EVENT_RECORD {
        match &self.0 {
            EventRecordInner::Raw(evt) => evt,
            EventRecordInner::Owned(evt) => evt.as_raw(),
        }
    }

    /// The provider that wrote the event.
    pub fn provider_id(&self) -> GUID {
        self.event_header().ProviderId
    }

    /// The event's ID, which identifies it among its provider's manifest-based events. Always 0 for
    /// TraceLogging events.
    pub fn id(&self) -> u16 {
        self.event_header().EventDescriptor.Id
    }

    /// The version of the event's definition.
    pub fn version(&self) -> u8 {
        self.event_header().EventDescriptor.Version
    }

    /// The event's severity or verbosity: lower levels are more severe.
    pub fn level(&self) -> u8 {
        self.event_header().EventDescriptor.Level
    }

    /// The step in an operation that the event represents, such as start or stop.
    pub fn opcode(&self) -> u8 {
        self.event_header().EventDescriptor.Opcode
    }

    /// The provider-defined task that the event belongs to.
    pub fn task(&self) -> u16 {
        self.event_header().EventDescriptor.Task
    }

    /// The bitmask of provider-defined categories that the event belongs to.
    pub fn keyword(&self) -> u64 {
        self.event_header().EventDescriptor.Keyword
    }

    /// The process that wrote the event.
    pub fn process_id(&self) -> u32 {
        self.event_header().ProcessId
    }

    /// The thread that wrote the event.
    pub fn thread_id(&self) -> u32 {
        self.event_header().ThreadId
    }

    /// The activity that the event is part of; zero if none.
    pub fn activity_id(&self) -> GUID {
        self.event_header().ActivityId
    }

    /// When the event was written, as a `FILETIME` value: the number of 100-nanosecond intervals since
    /// January 1, 1601 (UTC). See also [`system_time`](Self::system_time).
    ///
    /// For an event from a trace you opened yourself with `PROCESS_TRACE_MODE_RAW_TIMESTAMP`, this is
    /// in the units of the session's clock instead.
    pub fn timestamp(&self) -> i64 {
        self.event_header().TimeStamp
    }

    /// When the event was written, as a [`SystemTime`].
    ///
    /// Not meaningful if [`timestamp`](Self::timestamp) isn't a `FILETIME`.
    ///
    /// `SystemTime` needs the standard library. This crate always uses it for now, but once it supports
    /// `no_std`, this will only be available with a `std` feature. [`timestamp`](Self::timestamp) will
    /// always be available.
    pub fn system_time(&self) -> SystemTime {
        const UNIX_EPOCH_FILETIME: u64 = 116_444_736_000_000_000;
        let duration =
            |ticks: u64| Duration::new(ticks / 10_000_000, (ticks % 10_000_000) as u32 * 100);
        let filetime = self.timestamp().max(0) as u64;
        match filetime.checked_sub(UNIX_EPOCH_FILETIME) {
            Some(since_epoch) => UNIX_EPOCH + duration(since_epoch),
            None => UNIX_EPOCH - duration(UNIX_EPOCH_FILETIME - filetime),
        }
    }

    /// Returns the whole event header.
    pub fn event_header(&self) -> &EVENT_HEADER {
        &self.as_raw().EventHeader
    }

    /// Returns the buffer context (processor number and logger ID).
    pub fn buffer_context(&self) -> &ETW_BUFFER_CONTEXT {
        &self.as_raw().BufferContext
    }

    /// Copies any data borrowed from the ETW callback so the event can be kept
    /// after the consumer has moved on to the next event.
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "EventRecord"))]
    pub fn into_owned(self) -> EventRecord<'static> {
        match self.0 {
            EventRecordInner::Owned(evt) => EventRecord(EventRecordInner::Owned(evt)),
            EventRecordInner::Raw(_) => self.to_owned(),
        }
    }

    /// Creates a `'static` copy of this event without consuming it.
    pub fn to_owned(&self) -> EventRecord<'static> {
        // SAFETY: `as_raw`'s buffers are valid.
        EventRecord(EventRecordInner::Owned(unsafe {
            EventRecordOwned::copy(self.as_raw())
        }))
    }

    /// Returns the event's payload bytes.
    pub fn user_data(&self) -> &[u8] {
        // SAFETY: `as_raw`'s buffers are valid.
        unsafe { user_data(self.as_raw()) }
    }

    /// Iterates over the event's extended data items (e.g. related activity ID, stack trace,
    /// TraceLogging schema).
    pub fn extended_data_items(&self) -> impl Iterator<Item = ExtendedDataItem<'_>> {
        // SAFETY: `as_raw`'s buffers are valid.
        let items = unsafe { extended_items(self.as_raw()) };
        items.iter().map(|item| ExtendedDataItem {
            ext_type: item.ExtType,
            flags: item.Anonymous._bitfield,
            // SAFETY: as above.
            data: unsafe { item_data(item) },
        })
    }

    /// Validates `bytes` as a serialized event (see [`to_serialized`](Self::to_serialized)) and copies
    /// it into an owned event.
    ///
    /// Returns `HRESULT_FROM_WIN32(ERROR_INVALID_DATA)` if `bytes` is malformed.
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "EventRecord"))]
    pub fn from_serialized(bytes: &[u8]) -> Result<EventRecord<'static>, crate::Error> {
        let Some((mut items, user_data)) = parse_serialized(bytes) else {
            return Err(crate::Error::from_hresult(crate::error::E_INVALID_DATA));
        };
        // `parse_serialized` checked that both lengths fit.
        let evt = EVENT_RECORD {
            EventHeader: read_struct(&bytes[SERIALIZED_HEADER_OFFSET..SERIALIZED_PREFIX_LEN]),
            BufferContext: read_struct(
                &bytes[SERIALIZED_BUFFER_CONTEXT_OFFSET..SERIALIZED_HEADER_OFFSET],
            ),
            ExtendedDataCount: items.len() as u16,
            ExtendedData: items.as_mut_ptr(),
            UserDataLength: user_data.len() as u16,
            UserData: user_data.as_ptr().cast_mut().cast(),
            UserContext: std::ptr::null_mut(),
        };
        // SAFETY: `items`, and the parts of `bytes` they and `evt` point to, outlive the copy.
        Ok(unsafe { EventRecord::from_ref(&evt) }.into_owned())
    }

    /// Serializes the event into a single self-contained byte buffer that can be stored or
    /// sent elsewhere and read back with [`from_serialized`](Self::from_serialized).
    ///
    /// The format is `TDH_SERIALIZED_EVENT_RECORD` from `tdhEx1.h`, so the bytes are
    /// interchangeable with `TdhEx1SerializeEventRecord` / `TdhEx1DeserializeEventRecord`.
    /// Layout, with integers in little-endian order:
    ///
    /// | Field | Size |
    /// |-------|------|
    /// | `Size`: total size of the serialized event in bytes | `u32` |
    /// | `ETW_BUFFER_CONTEXT`, in its Windows in-memory layout | 4 bytes |
    /// | `EVENT_HEADER`, in its Windows in-memory layout | 80 bytes |
    /// | Extended data items, present iff `EventHeader.Flags` has `EVENT_HEADER_FLAG_EXTENDED_INFO`. Each is the first 8 bytes of `EVENT_HEADER_EXTENDED_DATA_ITEM` (`Reserved1`, `ExtType`, `Linkage:1`/`Reserved2:15`, `DataSize`; `Linkage` is set if another item follows), then `DataSize` bytes of data zero-padded to a multiple of 8 | variable |
    /// | User data | the remaining bytes (at most 65535) |
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "EventRecord"))]
    pub fn to_serialized(&self) -> Vec<u8> {
        let evt = self.as_raw();
        // SAFETY: `as_raw`'s buffers are valid, and `write_serialized` writes `total_len` bytes.
        unsafe {
            let total_len = serialized_len(evt);
            let mut bytes = Vec::with_capacity(total_len as usize);
            write_serialized(bytes.as_mut_ptr(), evt, total_len);
            bytes.set_len(total_len as usize);
            bytes
        }
    }
}

/// Summarizes the event, without its payload.
impl fmt::Debug for EventRecord<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventRecord")
            .field("provider_id", &DebugGuid(self.provider_id()))
            .field("id", &self.id())
            .field("version", &self.version())
            .field("level", &self.level())
            .field("opcode", &self.opcode())
            .field("task", &self.task())
            .field("keyword", &format_args!("{:#x}", self.keyword()))
            .field("process_id", &self.process_id())
            .field("thread_id", &self.thread_id())
            .field("timestamp", &self.timestamp())
            .field("user_data_len", &self.user_data().len())
            .finish_non_exhaustive()
    }
}

// windows-sys GUIDs don't implement `Debug`.
struct DebugGuid(GUID);

impl fmt::Debug for DebugGuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let GUID {
            data1,
            data2,
            data3,
            data4: [a, b, node @ ..],
        } = self.0;
        write!(f, "{data1:08x}-{data2:04x}-{data3:04x}-{a:02x}{b:02x}-")?;
        node.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl<'a> ToOwned for EventRecord<'a> {
    type Owned = EventRecord<'a>;

    fn to_owned(&self) -> Self::Owned {
        EventRecord::to_owned(self)
    }
}

impl EventRecordOwned {
    // SAFETY: same buffer-validity contract as `EventRecord::from_ref`.
    unsafe fn copy(evt: &EVENT_RECORD) -> Self {
        let items = unsafe { extended_items(evt) };
        let user_data = unsafe { user_data(evt) };

        let data_offset = size_of::<EVENT_RECORD>() + size_of_val(items);
        let size = data_offset as u64 + unsafe { padded_items_len(items) } + user_data.len() as u64;
        let layout = usize::try_from(size)
            .ok()
            .and_then(|size| Layout::from_size_align(size, OWNED_ALIGNMENT).ok())
            .expect("event too large");

        // SAFETY: `layout` isn't empty. The writes follow the layout described on `EventRecordOwned`,
        // whose size was computed above, so they're in bounds and aligned.
        unsafe {
            let base = alloc(layout);
            let Some(record) = NonNull::new(base.cast::<EVENT_RECORD>()) else {
                handle_alloc_error(layout);
            };

            // Copies `data` to `offset`, returning a pointer to the copy: null if it's empty.
            let copy_data = |offset: usize, data: &[u8]| -> *mut u8 {
                if data.is_empty() {
                    return std::ptr::null_mut();
                }
                let dst = base.add(offset);
                std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
                dst
            };

            let new_items = base
                .add(size_of::<EVENT_RECORD>())
                .cast::<EVENT_HEADER_EXTENDED_DATA_ITEM>();
            let mut offset = data_offset;
            for (i, item) in items.iter().enumerate() {
                let data = item_data(item);
                new_items.add(i).write(EVENT_HEADER_EXTENDED_DATA_ITEM {
                    DataSize: data.len() as u16,
                    DataPtr: copy_data(offset, data).expose_provenance() as u64,
                    ..*item
                });
                offset += padded_ext_data_len(data.len());
            }

            record.write(EVENT_RECORD {
                ExtendedDataCount: items.len() as u16,
                ExtendedData: if items.is_empty() {
                    std::ptr::null_mut()
                } else {
                    new_items
                },
                UserDataLength: user_data.len() as u16,
                UserData: copy_data(offset, user_data).cast(),
                // Belongs to the trace, which this can outlive.
                UserContext: std::ptr::null_mut(),
                ..*evt
            });
            EventRecordOwned {
                record,
                size: layout.size(),
            }
        }
    }

    fn as_raw(&self) -> &EVENT_RECORD {
        // SAFETY: `record` is valid until this is dropped, and never modified.
        unsafe { self.record.as_ref() }
    }
}

impl Drop for EventRecordOwned {
    fn drop(&mut self) {
        // SAFETY: allocated by `copy` with this layout, which was valid then. Nothing in it needs
        // dropping.
        unsafe {
            let layout = Layout::from_size_align_unchecked(self.size, OWNED_ALIGNMENT);
            dealloc(self.record.as_ptr().cast(), layout);
        }
    }
}

/// Like `slice::from_raw_parts`, but tolerates the null pointers ETW uses for empty buffers.
unsafe fn raw_slice<'s, T>(ptr: *const T, len: usize) -> &'s [T] {
    if len == 0 || ptr.is_null() {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }
}

unsafe fn extended_items(evt: &EVENT_RECORD) -> &[EVENT_HEADER_EXTENDED_DATA_ITEM] {
    unsafe { raw_slice(evt.ExtendedData, evt.ExtendedDataCount as usize) }
}

unsafe fn item_data(item: &EVENT_HEADER_EXTENDED_DATA_ITEM) -> &[u8] {
    unsafe { raw_slice(item.DataPtr as *const u8, item.DataSize as usize) }
}

unsafe fn user_data(evt: &EVENT_RECORD) -> &[u8] {
    unsafe { raw_slice(evt.UserData as *const u8, evt.UserDataLength as usize) }
}

/// An extended data item attached to an event.
#[derive(Clone, Copy, Debug)]
pub struct ExtendedDataItem<'a> {
    /// The `EVENT_HEADER_EXT_TYPE_*` value.
    pub ext_type: u16,
    /// Bit 0 is the linkage bit (set if another item follows); the rest are reserved.
    pub flags: u16,
    /// The item's data.
    pub data: &'a [u8],
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ext_item(
        reserved1: u16,
        ext_type: u16,
        linkage: bool,
        data: &[u8],
    ) -> EVENT_HEADER_EXTENDED_DATA_ITEM {
        let mut item = EVENT_HEADER_EXTENDED_DATA_ITEM {
            Reserved1: reserved1,
            ExtType: ext_type,
            DataSize: data.len() as u16,
            DataPtr: data.as_ptr() as u64,
            ..Default::default()
        };
        item.Anonymous._bitfield = linkage as u16;
        item
    }

    fn raw_record(
        ext: &mut [EVENT_HEADER_EXTENDED_DATA_ITEM],
        user_data: &mut [u8],
    ) -> EVENT_RECORD {
        let mut record = EVENT_RECORD::default();
        record.EventHeader.ProviderId = GUID::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
        record.EventHeader.ThreadId = 42;
        record.EventHeader.ProcessId = 7;
        record.EventHeader.TimeStamp = 0x1122_3344_5566_7788;
        record.EventHeader.EventDescriptor.Id = 5;
        record.EventHeader.EventDescriptor.Keyword = 0x8000_0000_0000_0001;
        if !ext.is_empty() {
            record.EventHeader.Flags = EVENT_HEADER_FLAG_EXTENDED_INFO as u16;
        }
        record.BufferContext.LoggerId = 3;
        record.ExtendedDataCount = ext.len() as u16;
        record.ExtendedData = ext.as_mut_ptr();
        record.UserDataLength = user_data.len() as u16;
        record.UserData = user_data.as_mut_ptr().cast();
        record
    }

    fn assert_same_event(a: &EventRecord, b: &EventRecord) {
        assert_eq!(
            struct_bytes(a.event_header()),
            struct_bytes(b.event_header())
        );
        assert_eq!(
            struct_bytes(a.buffer_context()),
            struct_bytes(b.buffer_context())
        );
        assert_eq!(a.user_data(), b.user_data());
        let items = |evt: &EventRecord| {
            let reserved1 = unsafe { extended_items(evt.as_raw()) }
                .iter()
                .map(|item| item.Reserved1);
            evt.extended_data_items()
                .zip(reserved1)
                .map(|(i, reserved1)| (reserved1, i.ext_type, i.flags, i.data.to_vec()))
                .collect::<Vec<_>>()
        };
        assert_eq!(items(a), items(b));
    }

    #[test]
    fn serialize_round_trip() -> Result<(), crate::Error> {
        let (data1, data2) = ([0xAAu8; 16], [0xBBu8; 3]);
        let mut ext = [
            ext_item(0x1234, 1, true, &data1),
            ext_item(0x5678, 11, false, &data2),
        ];
        let mut user_data = [1u8, 2, 3, 4, 5];
        let record = raw_record(&mut ext, &mut user_data);
        let raw = unsafe { EventRecord::from_ref(&record) };
        assert!(raw.is_borrowed());
        assert!(std::ptr::eq(raw.as_raw(), &record));

        let bytes = raw.to_serialized();
        // The 3-byte item is zero-padded to 8 bytes
        assert_eq!(bytes.len(), SERIALIZED_PREFIX_LEN + (8 + 16) + (8 + 8) + 5);
        assert_eq!(
            &bytes[SERIALIZED_PREFIX_LEN + 24 + 8..][..8],
            [0xBB, 0xBB, 0xBB, 0, 0, 0, 0, 0]
        );
        // TDH_SERIALIZED_EVENT_RECORD: Size, BufferContext, EventHeader
        assert_eq!(&bytes[..4], (bytes.len() as u32).to_le_bytes());
        assert_eq!(&bytes[4..8], struct_bytes(&record.BufferContext));
        assert_eq!(&bytes[8..88], struct_bytes(&record.EventHeader));
        // Owned and borrowed records serialize identically
        let owned = raw.to_owned();
        assert!(owned.is_owned());
        assert_eq!(owned.to_serialized(), bytes);
        assert_same_event(&raw, &owned);

        // Serialized bytes needn't be aligned
        let mut unaligned = vec![0; bytes.len() + 1];
        unaligned[1..].copy_from_slice(&bytes);
        let deserialized = EventRecord::from_serialized(&unaligned[1..])?;
        assert!(deserialized.is_owned());
        assert_same_event(&raw, &deserialized);
        assert_eq!(
            deserialized
                .extended_data_items()
                .map(|i| i.flags)
                .collect::<Vec<_>>(),
            [1, 0]
        );
        assert_eq!(
            deserialized.event_header().EventDescriptor.Keyword,
            0x8000_0000_0000_0001
        );
        assert_eq!(deserialized.to_serialized(), bytes);

        Ok(())
    }

    #[test]
    fn serialize_round_trip_without_extended_data_or_user_data() -> Result<(), crate::Error> {
        let record = raw_record(&mut [], &mut []);
        let raw = unsafe { EventRecord::from_ref(&record) };

        let bytes = raw.to_serialized();
        assert_eq!(bytes.len(), SERIALIZED_PREFIX_LEN);
        assert_same_event(&raw, &raw.to_owned());

        let deserialized = EventRecord::from_serialized(&bytes)?;
        assert_same_event(&raw, &deserialized);
        assert_eq!(deserialized.extended_data_items().count(), 0);
        assert!(deserialized.user_data().is_empty());

        Ok(())
    }

    #[test]
    fn system_time_converts_any_filetime() {
        let system_time = |filetime| {
            let mut record = raw_record(&mut [], &mut []);
            record.EventHeader.TimeStamp = filetime;
            let evt = unsafe { EventRecord::from_ref(&record) };
            assert_eq!(evt.timestamp(), filetime);
            evt.system_time()
        };
        // 2009-07-25 23:00:00.1234567 UTC
        assert_eq!(
            system_time(128_930_364_001_234_567),
            UNIX_EPOCH + Duration::new(1_248_562_800, 123_456_700)
        );
        let start_of_1601 = UNIX_EPOCH - Duration::from_secs(11_644_473_600);
        assert_eq!(system_time(0), start_of_1601);
        // Deserialized events can contain anything, which mustn't panic.
        assert_eq!(system_time(i64::MIN), start_of_1601);
        assert!(system_time(i64::MAX) > UNIX_EPOCH);
    }

    #[test]
    fn debug_formats_provider_id() {
        let record = raw_record(&mut [], &mut []);
        let debug = format!("{:?}", unsafe { EventRecord::from_ref(&record) });
        assert!(
            debug.contains("provider_id: 01234567-89ab-cdef-0123-456789abcdef, id: 5,"),
            "{debug}"
        );
    }

    #[test]
    fn from_serialized_rejects_malformed_bytes() {
        let data = [0xAAu8; 4];
        let mut ext = [ext_item(0, 1, false, &data)];
        let record = raw_record(&mut ext, &mut []);
        let bytes = unsafe { EventRecord::from_ref(&record) }.to_serialized();

        let with_size = |mut b: Vec<u8>| {
            let len = b.len() as u32;
            b[..4].copy_from_slice(&len.to_le_bytes());
            b
        };
        // Cuts into the item's padding, which TdhEx1DeserializeEventRecord requires
        let truncated_padding = with_size(bytes[..bytes.len() - 1].to_vec());
        let wrong_size = {
            let mut b = bytes.clone();
            b.push(0);
            b
        };
        let missing_item = with_size(bytes[..SERIALIZED_PREFIX_LEN].to_vec());
        let too_much_user_data = {
            let record = raw_record(&mut [], &mut []);
            let mut b = unsafe { EventRecord::from_ref(&record) }.to_serialized();
            b.resize(b.len() + u16::MAX as usize + 1, 0);
            with_size(b)
        };

        for malformed in [
            bytes[..10].to_vec(),
            truncated_padding,
            wrong_size,
            missing_item,
            too_much_user_data,
        ] {
            let err = EventRecord::from_serialized(&malformed)
                .expect_err("malformed bytes were accepted");
            assert_eq!(err.code(), crate::error::E_INVALID_DATA);
        }
    }

    #[test]
    fn null_extended_data_pointers() {
        let mut user_data = [10u8, 20, 30, 40];

        // Null ExtendedData pointer with non-zero count must not UB or panic.
        let mut record = raw_record(&mut [], &mut user_data);
        record.ExtendedData = std::ptr::null_mut();
        record.ExtendedDataCount = 2;
        let raw = unsafe { EventRecord::from_ref(&record) };
        assert_eq!(raw.extended_data_items().count(), 0);
        assert_eq!(raw.to_owned().user_data(), &user_data);

        // Null item DataPtr with non-zero DataSize must not corrupt user_data_offset.
        let mut ext = [EVENT_HEADER_EXTENDED_DATA_ITEM {
            ExtType: 1,
            DataSize: 16,
            DataPtr: 0,
            ..Default::default()
        }];
        let record = raw_record(&mut ext, &mut user_data);
        let owned = unsafe { EventRecord::from_ref(&record) }.into_owned();
        let items: Vec<_> = owned.extended_data_items().collect();
        assert_eq!(items.len(), 1);
        assert!(items[0].data.is_empty());
        assert_eq!(owned.user_data(), &user_data);
    }

    // Every pointer in an owned event's `EVENT_RECORD` must be into its own allocation.
    #[test]
    fn owned_events_are_independent() {
        let copy = {
            let (mut data1, mut data2) = ([0xAAu8; 16], [0xBBu8; 3]);
            let mut ext = [ext_item(7, 1, true, &data1), ext_item(8, 11, false, &data2)];
            let mut user_data = [1u8, 2, 3, 4, 5];
            let record = raw_record(&mut ext, &mut user_data);
            let owned = unsafe { EventRecord::from_ref(&record) }.into_owned();
            let copy = owned.to_owned();
            drop(owned);
            data1.fill(0);
            data2.fill(0);
            ext.fill(Default::default());
            user_data.fill(0);
            copy
        };

        // Moving the event, including to another thread, doesn't invalidate the pointers.
        let copy = std::thread::spawn(move || Box::new(copy)).join().unwrap();
        let record = copy.as_raw();
        assert!(record.UserContext.is_null());
        assert_eq!(unsafe { user_data(record) }, [1, 2, 3, 4, 5]);
        let items = unsafe { extended_items(record) };
        assert_eq!(items.len(), 2);
        assert_eq!(unsafe { item_data(&items[0]) }, [0xAA; 16]);
        assert_eq!(unsafe { item_data(&items[1]) }, [0xBB; 3]);
        // As in ETW's own buffers and the serialized format, data is aligned.
        assert!(items.iter().all(|item| item.DataPtr.is_multiple_of(8)));
        assert!((record.UserData as usize).is_multiple_of(8));
    }

    #[test]
    fn to_owned_returns_static() {
        let owned: EventRecord<'static> = {
            let mut user_data = [1u8, 2, 3];
            let record = raw_record(&mut [], &mut user_data);
            let raw = unsafe { EventRecord::from_ref(&record) };
            // `ToOwned` trait impl still works alongside the inherent `'static`-returning method.
            let via_trait = std::borrow::ToOwned::to_owned(&raw);
            assert_eq!(via_trait.user_data(), &[1, 2, 3]);
            raw.to_owned()
        };
        assert_eq!(owned.user_data(), &[1, 2, 3]);
    }
}
