use std::borrow::{Cow, ToOwned};
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::System::Diagnostics::Etw::{
    ETW_BUFFER_CONTEXT, EVENT_HEADER, EVENT_HEADER_EXTENDED_DATA_ITEM,
    EVENT_HEADER_FLAG_EXTENDED_INFO, EVENT_RECORD,
};
use windows_sys::core::GUID;

/// An ETW event, either borrowed from the ETW callback, deep-copied into owned storage, or
/// backed by validated serialized bytes (see [`EventRecord::from_serialized`]).
///
/// Events are immutable and can be sent to and shared between threads, for as long as `'a` allows.
pub struct EventRecord<'a>(EventRecordInner<'a>);

// SAFETY: only `EventRecordInner::Raw` isn't `Send` and `Sync` already, because `EVENT_RECORD` holds
// raw pointers. Its constructors require everything they point to to stay valid and unmodified for
// `'a` whichever thread reads it, and `EventRecord` never writes through them.
unsafe impl Send for EventRecord<'_> {}
unsafe impl Sync for EventRecord<'_> {}

enum EventRecordInner<'a> {
    /// A deep copy of an event; see [`EventRecord::into_owned`].
    Owned(EventRecordOwned),
    /// An event borrowed from the ETW callback.
    Raw(&'a EVENT_RECORD),
    /// An event in a self-contained byte format; see [`EventRecord::serialize`] for the layout.
    /// Created by [`EventRecord::from_serialized`].
    Serialized(EventRecordSerialized),
}

/// A deep copy of an ETW event that does not borrow from the ETW callback.
///
/// Stored as a single 8-byte-aligned allocation in `TDH_SERIALIZED_EVENT_RECORD` layout so
/// `EVENT_HEADER` (at offset 8) and `ETW_BUFFER_CONTEXT` (at offset 4) can be borrowed directly
/// without copying, `EventRecord` stays small (32 bytes), and `serialize()` is a single `memcpy`.
#[derive(Clone)]
pub(crate) struct EventRecordOwned {
    words: Box<[u64]>,
    len: u32,
    user_data_offset: u32,
}

/// An event in the `TDH_SERIALIZED_EVENT_RECORD` format (see [`EventRecord::serialize`]).
///
/// The bytes can only come from [`EventRecord::from_serialized`], which validates them, so
/// accessing the event never re-validates or panics.
#[derive(Clone)]
pub(crate) struct EventRecordSerialized {
    bytes: Vec<u8>,
    // Where the user data starts; the extended data items run from SERIALIZED_PREFIX_LEN to here.
    user_data_offset: u32,
}

impl EventRecordSerialized {
    fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    fn event_header(&self) -> EVENT_HEADER {
        serialized_event_header(&self.bytes)
    }

    fn buffer_context(&self) -> ETW_BUFFER_CONTEXT {
        serialized_buffer_context(&self.bytes)
    }

    fn extended_data_items(&self) -> &[u8] {
        &self.bytes[SERIALIZED_PREFIX_LEN..self.user_data_offset as usize]
    }

    fn user_data(&self) -> &[u8] {
        &self.bytes[self.user_data_offset as usize..]
    }
}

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

// Copying and borrowing these in-place inside an 8-byte-aligned buffer is only sound if they
// have no padding and fit the offsets and alignments above.
const _: () = assert!(size_of::<EVENT_HEADER>() == 80);
const _: () = assert!(align_of::<EVENT_HEADER>() <= align_of::<u64>());
const _: () = assert!(SERIALIZED_HEADER_OFFSET.is_multiple_of(align_of::<EVENT_HEADER>()));
const _: () = assert!(size_of::<ETW_BUFFER_CONTEXT>() == 4);
const _: () = assert!(align_of::<ETW_BUFFER_CONTEXT>() <= 4);
const _: () =
    assert!(SERIALIZED_BUFFER_CONTEXT_OFFSET.is_multiple_of(align_of::<ETW_BUFFER_CONTEXT>()));
const _: () = assert!(SERIALIZED_PREFIX_LEN == 88);
const _: () = assert!(size_of::<EventRecord<'_>>() <= 32);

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

// Computes `(total_len, user_data_offset)` for `evt` in `TDH_SERIALIZED_EVENT_RECORD` layout.
// SAFETY: same buffer-validity contract as `EventRecord::from_ref`.
unsafe fn serialized_raw_sizes(evt: &EVENT_RECORD) -> (usize, usize) {
    let raw_exdi = unsafe {
        raw_slice(
            evt.ExtendedData as *const EVENT_HEADER_EXTENDED_DATA_ITEM,
            evt.ExtendedDataCount as usize,
        )
    };
    let user_data = unsafe { raw_slice(evt.UserData as *const u8, evt.UserDataLength as usize) };
    let ext_len: usize = raw_exdi
        .iter()
        .map(|exdi| {
            let data_len = if exdi.DataPtr == 0 {
                0
            } else {
                exdi.DataSize as usize
            };
            EXT_ITEM_HEADER_LEN + padded_ext_data_len(data_len)
        })
        .sum();
    let user_data_offset = SERIALIZED_PREFIX_LEN + ext_len;
    (user_data_offset + user_data.len(), user_data_offset)
}

// Writes `evt` in `TDH_SERIALIZED_EVENT_RECORD` layout into `dst`.
// SAFETY: `dst` must be valid for `total_len` writable bytes (from `serialized_raw_sizes(evt)`),
// and `evt` must satisfy `EventRecord::from_ref`'s buffer-validity contract.
unsafe fn write_serialized_raw(dst: *mut u8, evt: &EVENT_RECORD, total_len: usize) {
    let raw_exdi = unsafe {
        raw_slice(
            evt.ExtendedData as *const EVENT_HEADER_EXTENDED_DATA_ITEM,
            evt.ExtendedDataCount as usize,
        )
    };
    let user_data = unsafe { raw_slice(evt.UserData as *const u8, evt.UserDataLength as usize) };

    let size_u32 = u32::try_from(total_len).expect("event too large");
    let mut header = evt.EventHeader;
    if raw_exdi.is_empty() {
        header.Flags &= !(EVENT_HEADER_FLAG_EXTENDED_INFO as u16);
    } else {
        header.Flags |= EVENT_HEADER_FLAG_EXTENDED_INFO as u16;
    }

    let mut pos = 0usize;
    unsafe {
        let size_bytes = size_u32.to_le_bytes();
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
            let item_data = raw_slice(exdi.DataPtr as *const u8, exdi.DataSize as usize);
            let data_size = u16::try_from(item_data.len()).expect("extended data item too large");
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
    debug_assert_eq!(pos, total_len);
}

/// Validates serialized bytes, returning the extended data item region and the user data.
/// Applies the same checks as TdhEx1DeserializeEventRecord.
fn parse_serialized(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    if bytes.len() < SERIALIZED_PREFIX_LEN {
        return None;
    }
    let size = u32::from_le_bytes(bytes[..SERIALIZED_BUFFER_CONTEXT_OFFSET].try_into().ok()?);
    if size as usize != bytes.len() {
        return None;
    }

    let header_flags = read_u16(bytes, SERIALIZED_HEADER_FLAGS_OFFSET);
    let mut ext_end = SERIALIZED_PREFIX_LEN;
    if header_flags & EVENT_HEADER_FLAG_EXTENDED_INFO as u16 != 0 {
        let mut item_count = 0usize;
        loop {
            if bytes.len() - ext_end < EXT_ITEM_HEADER_LEN {
                return None;
            }
            item_count += 1;
            if item_count > u16::MAX as usize {
                return None;
            }
            let flags = read_u16(bytes, ext_end + 4);
            let padded_size = padded_ext_data_len(read_u16(bytes, ext_end + 6) as usize);
            ext_end += EXT_ITEM_HEADER_LEN;
            if bytes.len() - ext_end < padded_size {
                return None;
            }
            ext_end += padded_size;
            if flags & EXT_ITEM_LINKAGE == 0 {
                break;
            }
        }
    }

    let user_data = &bytes[ext_end..];
    if user_data.len() > u16::MAX as usize {
        return None;
    }

    Some((&bytes[SERIALIZED_PREFIX_LEN..ext_end], user_data))
}

fn serialized_event_header(bytes: &[u8]) -> EVENT_HEADER {
    let header = &bytes[SERIALIZED_HEADER_OFFSET..SERIALIZED_PREFIX_LEN];
    // SAFETY: the slice is exactly size_of::<EVENT_HEADER>() bytes, and any bit pattern is valid
    unsafe { std::ptr::read_unaligned(header.as_ptr() as *const EVENT_HEADER) }
}

fn serialized_buffer_context(bytes: &[u8]) -> ETW_BUFFER_CONTEXT {
    let context = &bytes[SERIALIZED_BUFFER_CONTEXT_OFFSET..SERIALIZED_HEADER_OFFSET];
    // SAFETY: the slice is exactly size_of::<ETW_BUFFER_CONTEXT>() bytes, and any bit pattern is valid
    unsafe { std::ptr::read_unaligned(context.as_ptr() as *const ETW_BUFFER_CONTEXT) }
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

    /// Returns `true` if this event is backed by `TDH_SERIALIZED_EVENT_RECORD` bytes.
    pub fn is_serialized(&self) -> bool {
        matches!(self.0, EventRecordInner::Serialized(_))
    }

    /// Returns the underlying `EVENT_RECORD` reference if this event borrows one, as events from a
    /// [`BorrowedTrace`](crate::consumer::BorrowedTrace) or in an
    /// [`EventProcessor`](crate::consumer::EventProcessor) do. Owned and serialized events don't.
    pub fn as_raw(&self) -> Option<&'a EVENT_RECORD> {
        match &self.0 {
            EventRecordInner::Raw(evt) => Some(evt),
            _ => None,
        }
    }

    /// Returns the backing `TDH_SERIALIZED_EVENT_RECORD` bytes if this event was created with
    /// [`from_serialized`](Self::from_serialized).
    pub fn as_serialized_bytes(&self) -> Option<&[u8]> {
        match &self.0 {
            EventRecordInner::Serialized(evt) => Some(evt.as_bytes()),
            _ => None,
        }
    }

    /// Unwraps the backing `TDH_SERIALIZED_EVENT_RECORD` bytes without copying if this event was
    /// created with [`from_serialized`](Self::from_serialized).
    pub fn into_serialized_bytes(self) -> Option<Vec<u8>> {
        match self.0 {
            EventRecordInner::Serialized(evt) => Some(evt.into_bytes()),
            _ => None,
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

    /// When the event was written.
    ///
    /// Not meaningful for an event from a trace you opened yourself with
    /// `PROCESS_TRACE_MODE_RAW_TIMESTAMP`; use `event_header().TimeStamp` instead.
    pub fn timestamp(&self) -> SystemTime {
        // `TimeStamp` is a FILETIME: 100 ns intervals since 1601.
        const UNIX_EPOCH_FILETIME: u64 = 116_444_736_000_000_000;
        let duration =
            |ticks: u64| Duration::new(ticks / 10_000_000, (ticks % 10_000_000) as u32 * 100);
        let filetime = self.event_header().TimeStamp.max(0) as u64;
        match filetime.checked_sub(UNIX_EPOCH_FILETIME) {
            Some(since_epoch) => UNIX_EPOCH + duration(since_epoch),
            None => UNIX_EPOCH - duration(UNIX_EPOCH_FILETIME - filetime),
        }
    }

    /// Returns the whole event header.
    pub fn event_header(&self) -> Cow<'_, EVENT_HEADER> {
        match &self.0 {
            EventRecordInner::Owned(evt) => Cow::Borrowed(evt.event_header()),
            EventRecordInner::Raw(evt) => Cow::Borrowed(&evt.EventHeader),
            EventRecordInner::Serialized(evt) => Cow::Owned(evt.event_header()),
        }
    }

    /// Returns the buffer context (processor number and logger ID).
    pub fn buffer_context(&self) -> Cow<'_, ETW_BUFFER_CONTEXT> {
        match &self.0 {
            EventRecordInner::Owned(evt) => Cow::Borrowed(evt.buffer_context()),
            EventRecordInner::Raw(evt) => Cow::Borrowed(&evt.BufferContext),
            EventRecordInner::Serialized(evt) => Cow::Owned(evt.buffer_context()),
        }
    }

    /// Copies any data borrowed from the ETW callback so the event can be kept
    /// after the consumer has moved on to the next event.
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "EventRecord"))]
    pub fn into_owned(self) -> EventRecord<'static> {
        match self.0 {
            EventRecordInner::Owned(evt) => EventRecord(EventRecordInner::Owned(evt)),
            // SAFETY: `EventRecordInner::Raw` can only be constructed through `unsafe` constructors
            // guaranteeing buffer validity for `'a`.
            EventRecordInner::Raw(evt) => EventRecord(EventRecordInner::Owned(unsafe {
                EventRecordOwned::from_raw(evt)
            })),
            EventRecordInner::Serialized(evt) => EventRecord(EventRecordInner::Serialized(evt)),
        }
    }

    /// Creates a `'static` copy of this event without consuming it.
    pub fn to_owned(&self) -> EventRecord<'static> {
        match &self.0 {
            EventRecordInner::Owned(evt) => EventRecord(EventRecordInner::Owned(evt.clone())),
            // SAFETY: `EventRecordInner::Raw` can only be constructed through `unsafe` constructors
            // guaranteeing buffer validity for `'a`.
            EventRecordInner::Raw(evt) => EventRecord(EventRecordInner::Owned(unsafe {
                EventRecordOwned::from_raw(evt)
            })),
            EventRecordInner::Serialized(evt) => {
                EventRecord(EventRecordInner::Serialized(evt.clone()))
            }
        }
    }

    /// Returns the event's payload bytes.
    pub fn user_data(&self) -> &[u8] {
        match &self.0 {
            EventRecordInner::Owned(evt) => evt.user_data(),
            EventRecordInner::Raw(evt) => unsafe {
                raw_slice(evt.UserData as *const u8, evt.UserDataLength as usize)
            },
            EventRecordInner::Serialized(evt) => evt.user_data(),
        }
    }

    /// Iterates over the event's extended data items (e.g. related activity ID, stack trace,
    /// TraceLogging schema).
    pub fn extended_data_items(&self) -> impl Iterator<Item = ExtendedDataItem<'_>> {
        self.extended_data_item_iter()
    }

    fn extended_data_item_iter(&self) -> ExtendedDataItemIterator<'_, 'a> {
        let serialized_items = match &self.0 {
            EventRecordInner::Owned(evt) => evt.extended_data_items(),
            EventRecordInner::Serialized(evt) => evt.extended_data_items(),
            EventRecordInner::Raw(_) => &[],
        };
        ExtendedDataItemIterator {
            evt: self,
            index: 0,
            serialized_items,
        }
    }

    /// Validates `bytes` as a serialized event (see [`serialize`](Self::serialize)) and wraps it.
    ///
    /// Returns `HRESULT_FROM_WIN32(ERROR_INVALID_DATA)` if `bytes` is malformed.
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "EventRecord"))]
    pub fn from_serialized(bytes: Vec<u8>) -> Result<EventRecord<'static>, crate::Error> {
        let Some((_, user_data)) = parse_serialized(&bytes) else {
            return Err(crate::Error::from_hresult(crate::error::E_INVALID_DATA));
        };
        let user_data_offset = (bytes.len() - user_data.len()) as u32;
        Ok(EventRecord(EventRecordInner::Serialized(
            EventRecordSerialized {
                bytes,
                user_data_offset,
            },
        )))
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
    pub fn serialize(&self) -> Vec<u8> {
        match &self.0 {
            EventRecordInner::Serialized(evt) => evt.bytes.clone(),
            EventRecordInner::Owned(evt) => evt.as_bytes().to_vec(),
            EventRecordInner::Raw(evt) => {
                // SAFETY: `EventRecordInner::Raw` can only be constructed through `unsafe`
                // constructors guaranteeing buffer validity for `'a`.
                let (total_len, _) = unsafe { serialized_raw_sizes(evt) };
                let mut bytes = Vec::with_capacity(total_len);
                unsafe {
                    write_serialized_raw(bytes.as_mut_ptr(), evt, total_len);
                    bytes.set_len(total_len);
                }
                bytes
            }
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
            .field("timestamp", &self.event_header().TimeStamp)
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
    pub(crate) unsafe fn from_raw(evt: &EVENT_RECORD) -> Self {
        let (total_len, user_data_offset) = unsafe { serialized_raw_sizes(evt) };
        let len = u32::try_from(total_len).expect("event too large");
        let user_data_offset = u32::try_from(user_data_offset).expect("event too large");
        let word_count = total_len.div_ceil(size_of::<u64>());
        let mut words = Box::<[u64]>::new_uninit_slice(word_count);
        let dst = words.as_mut_ptr().cast::<u8>();
        unsafe {
            write_serialized_raw(dst, evt, total_len);
            let tail_pad = word_count * size_of::<u64>() - total_len;
            if tail_pad != 0 {
                std::ptr::write_bytes(dst.add(total_len), 0, tail_pad);
            }
            EventRecordOwned {
                words: words.assume_init(),
                len,
                user_data_offset,
            }
        }
    }

    fn as_bytes(&self) -> &[u8] {
        // SAFETY: `len <= words.len() * size_of::<u64>()` and all bytes in `words` are initialized.
        unsafe { std::slice::from_raw_parts(self.words.as_ptr().cast::<u8>(), self.len as usize) }
    }

    fn event_header(&self) -> &EVENT_HEADER {
        // SAFETY: `words` is 8-byte aligned, `SERIALIZED_HEADER_OFFSET == 8`, and `len >= 88`.
        unsafe {
            &*(self
                .words
                .as_ptr()
                .cast::<u8>()
                .add(SERIALIZED_HEADER_OFFSET) as *const EVENT_HEADER)
        }
    }

    fn buffer_context(&self) -> &ETW_BUFFER_CONTEXT {
        // SAFETY: `words` is 8-byte aligned, `SERIALIZED_BUFFER_CONTEXT_OFFSET == 4`, and `len >= 88`.
        unsafe {
            &*(self
                .words
                .as_ptr()
                .cast::<u8>()
                .add(SERIALIZED_BUFFER_CONTEXT_OFFSET) as *const ETW_BUFFER_CONTEXT)
        }
    }

    fn extended_data_items(&self) -> &[u8] {
        &self.as_bytes()[SERIALIZED_PREFIX_LEN..self.user_data_offset as usize]
    }

    fn user_data(&self) -> &[u8] {
        &self.as_bytes()[self.user_data_offset as usize..]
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

/// Iterator returned by [`EventRecord::extended_data_items`].
pub struct ExtendedDataItemIterator<'a, 'evt> {
    evt: &'a EventRecord<'evt>,
    // Raw: index of the next item
    index: usize,
    // Owned/Serialized: the not-yet-iterated part of the (valid) extended data item region
    serialized_items: &'a [u8],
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

impl<'a, 'evt> Iterator for ExtendedDataItemIterator<'a, 'evt> {
    type Item = ExtendedDataItem<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_with_reserved1().map(|(_, item)| item)
    }
}

impl<'a, 'evt> ExtendedDataItemIterator<'a, 'evt> {
    // Also returns the item's Reserved1 field, which `serialize` preserves
    fn next_with_reserved1(&mut self) -> Option<(u16, ExtendedDataItem<'a>)> {
        match &self.evt.0 {
            EventRecordInner::Raw(evt) => unsafe {
                let items = raw_slice(
                    evt.ExtendedData as *const EVENT_HEADER_EXTENDED_DATA_ITEM,
                    evt.ExtendedDataCount as usize,
                );
                let exdi = items.get(self.index)?;
                self.index += 1;
                let exdi_data = raw_slice(exdi.DataPtr as *const u8, exdi.DataSize as usize);

                Some((
                    exdi.Reserved1,
                    ExtendedDataItem {
                        ext_type: exdi.ExtType,
                        flags: exdi.Anonymous._bitfield,
                        data: exdi_data,
                    },
                ))
            },
            EventRecordInner::Owned(_) | EventRecordInner::Serialized(_) => {
                let items = self.serialized_items;
                if items.is_empty() {
                    return None;
                }

                // Owned records are built in this layout, and `parse_serialized` checked serialized
                // ones, so every item header and its data are in bounds
                let reserved1 = read_u16(items, 0);
                let ext_type = read_u16(items, 2);
                let flags = read_u16(items, 4);
                let data_size = read_u16(items, 6) as usize;
                let padded = &items[EXT_ITEM_HEADER_LEN..];
                let data = &padded[..data_size];
                self.serialized_items = &padded[padded_ext_data_len(data_size)..];

                Some((
                    reserved1,
                    ExtendedDataItem {
                        ext_type,
                        flags,
                        data,
                    },
                ))
            }
        }
    }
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
            struct_bytes(&*a.event_header()),
            struct_bytes(&*b.event_header())
        );
        assert_eq!(
            struct_bytes(&*a.buffer_context()),
            struct_bytes(&*b.buffer_context())
        );
        assert_eq!(a.user_data(), b.user_data());
        let items = |evt: &EventRecord| {
            let mut iter = evt.extended_data_item_iter();
            std::iter::from_fn(|| iter.next_with_reserved1())
                .map(|(reserved1, i)| (reserved1, i.ext_type, i.flags, i.data.to_vec()))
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
        assert!(raw.as_raw().is_some());

        let bytes = raw.serialize();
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
        // Owned and Raw records serialize identically
        let owned = raw.to_owned();
        assert!(owned.is_owned());
        assert_eq!(owned.serialize(), bytes);
        assert_same_event(&raw, &owned);

        let serialized = EventRecord::from_serialized(bytes.clone())?;
        assert!(serialized.is_serialized());
        assert_eq!(serialized.as_serialized_bytes(), Some(bytes.as_slice()));
        assert_same_event(&raw, &serialized);
        assert_eq!(
            serialized
                .extended_data_items()
                .map(|i| i.flags)
                .collect::<Vec<_>>(),
            [1, 0]
        );
        assert_eq!(
            serialized.event_header().EventDescriptor.Keyword,
            0x8000_0000_0000_0001
        );
        assert_eq!(serialized.serialize(), bytes);
        assert_eq!(serialized.into_serialized_bytes(), Some(bytes));

        Ok(())
    }

    #[test]
    fn serialize_round_trip_without_extended_data_or_user_data() -> Result<(), crate::Error> {
        let record = raw_record(&mut [], &mut []);
        let raw = unsafe { EventRecord::from_ref(&record) };

        let bytes = raw.serialize();
        assert_eq!(bytes.len(), SERIALIZED_PREFIX_LEN);
        assert_same_event(&raw, &raw.to_owned());

        let serialized = EventRecord::from_serialized(bytes)?;
        assert_same_event(&raw, &serialized);
        assert_eq!(serialized.extended_data_items().count(), 0);
        assert!(serialized.user_data().is_empty());

        Ok(())
    }

    #[test]
    fn timestamp_converts_any_filetime() {
        let timestamp = |filetime| {
            let mut record = raw_record(&mut [], &mut []);
            record.EventHeader.TimeStamp = filetime;
            unsafe { EventRecord::from_ref(&record) }.timestamp()
        };
        // 2009-07-25 23:00:00.1234567 UTC
        assert_eq!(
            timestamp(128_930_364_001_234_567),
            UNIX_EPOCH + Duration::new(1_248_562_800, 123_456_700)
        );
        let start_of_1601 = UNIX_EPOCH - Duration::from_secs(11_644_473_600);
        assert_eq!(timestamp(0), start_of_1601);
        // Serialized events can contain anything, which mustn't panic.
        assert_eq!(timestamp(i64::MIN), start_of_1601);
        assert!(timestamp(i64::MAX) > UNIX_EPOCH);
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
        let bytes = unsafe { EventRecord::from_ref(&record) }.serialize();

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
            let mut b = unsafe { EventRecord::from_ref(&record) }.serialize();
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
            let err =
                EventRecord::from_serialized(malformed).expect_err("malformed bytes were accepted");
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
