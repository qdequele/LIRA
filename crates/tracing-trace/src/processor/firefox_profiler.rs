use std::collections::HashMap;

use fxprof_processed_profile::{
    CategoryHandle, CategoryPairHandle, CounterHandle, CpuDelta, Frame, FrameFlags, FrameInfo,
    MarkerFieldFlags, MarkerFieldFormat, MarkerLocations, ProcessHandle, Profile,
    ReferenceTimestamp, SamplingInterval, StaticSchemaMarker, StaticSchemaMarkerField,
    StringHandle, Timestamp,
};

use crate::entry::{
    Entry, MemoryStats, NewCallsite, NewSpan, ResourceId, SpanClose, SpanEnter, SpanExit, SpanId,
};
use crate::{Error, TraceReader};

pub fn to_firefox_profile<R: std::io::Read>(
    trace: TraceReader<R>,
    app: &str,
) -> Result<Profile, Error> {
    let mut profile = Profile::new(
        app,
        ReferenceTimestamp::from_millis_since_unix_epoch(0.0),
        SamplingInterval::from_nanos(15),
    );

    let mut last_timestamp = Timestamp::from_nanos_since_reference(0);
    let main = profile.add_process(app, 0, last_timestamp);

    let mut calls = HashMap::new();
    let mut threads = HashMap::new();
    let mut spans = HashMap::new();

    let category = profile.add_category("general", fxprof_processed_profile::CategoryColor::Blue);
    let subcategory = profile.add_subcategory(category, "subcategory");

    let mut last_memory = MemoryStats::default();

    let mut memory_counters = None;

    for entry in trace {
        let entry = entry?;
        match entry {
            Entry::NewCallsite(callsite) => {
                let string_handle = profile.intern_string(callsite.name.as_ref());
                calls.insert(callsite.call_id, (callsite, string_handle));
            }
            Entry::NewThread(thread) => {
                let thread_handle = profile.add_thread(
                    main,
                    thread.thread_id.to_usize() as u32,
                    last_timestamp,
                    threads.is_empty(),
                );
                if let Some(name) = &thread.name {
                    profile.set_thread_name(thread_handle, name)
                }
                threads.insert(thread.thread_id, thread_handle);
            }
            Entry::NewSpan(span) => {
                spans.insert(span.id, (span, SpanStatus::Outside));
            }
            Entry::SpanEnter(SpanEnter { id, time, memory }) => {
                let (_span, status) = spans.get_mut(&id).unwrap();

                let SpanStatus::Outside = status else {
                    continue;
                };

                *status = SpanStatus::Inside { time, memory };

                last_timestamp = Timestamp::from_nanos_since_reference(time.as_nanos() as u64);

                add_memory_samples(
                    &mut profile,
                    main,
                    memory,
                    last_timestamp,
                    &mut memory_counters,
                    &mut last_memory,
                );
            }
            Entry::SpanExit(SpanExit { id, time, memory }) => {
                let (span, status) = spans.get_mut(&id).unwrap();

                let SpanStatus::Inside { time: begin, memory: begin_memory } = status else {
                    continue;
                };
                last_timestamp = Timestamp::from_nanos_since_reference(time.as_nanos() as u64);

                let begin = *begin;
                let begin_memory = *begin_memory;

                *status = SpanStatus::Outside;

                let span = *span;
                let thread_handle = threads.get(&span.thread_id).unwrap();

                let frames = make_frames(span, &spans, &calls, subcategory);
                let stack =
                    profile.intern_stack_frames(*thread_handle, frames.iter().rev().cloned());

                profile.add_sample(*thread_handle, to_timestamp(begin), stack, CpuDelta::ZERO, 1);
                profile.add_sample(
                    *thread_handle,
                    to_timestamp(time),
                    stack,
                    CpuDelta::from_nanos((time - begin).as_nanos() as u64),
                    1,
                );

                add_memory_samples(
                    &mut profile,
                    main,
                    memory,
                    last_timestamp,
                    &mut memory_counters,
                    &mut last_memory,
                );

                let (callsite, name) = calls.get(&span.call_id).unwrap();

                let memory_delta =
                    begin_memory.zip(memory).and_then(|(begin, end)| end.checked_sub(begin));
                let marker = SpanMarker {
                    name: *name,
                    location: CallsiteLocation::new(&mut profile, callsite),
                    span_id: span.id.to_u64(),
                    thread_id: span.thread_id.to_usize(),
                    memory_delta,
                };

                let marker = profile.add_marker(
                    *thread_handle,
                    fxprof_processed_profile::MarkerTiming::Interval(
                        to_timestamp(begin),
                        to_timestamp(time),
                    ),
                    marker,
                );
                profile.set_marker_stack(*thread_handle, marker, stack);
            }
            Entry::Event(event) => {
                let span = event
                    .parent_id
                    .as_ref()
                    .and_then(|parent_id| spans.get(parent_id))
                    .and_then(|(span, status)| match status {
                        SpanStatus::Outside => None,
                        SpanStatus::Inside { .. } => Some(span),
                    })
                    .copied();
                let timestamp = to_timestamp(event.time);

                let thread_handle = threads.get(&event.thread_id).unwrap();

                let frames = span
                    .map(|span| make_frames(span, &spans, &calls, subcategory))
                    .unwrap_or_default();
                let stack =
                    profile.intern_stack_frames(*thread_handle, frames.iter().rev().cloned());

                profile.add_sample(*thread_handle, timestamp, stack, CpuDelta::ZERO, 1);

                let memory_delta = add_memory_samples(
                    &mut profile,
                    main,
                    event.memory,
                    last_timestamp,
                    &mut memory_counters,
                    &mut last_memory,
                );

                let (callsite, name) = calls.get(&event.call_id).unwrap();

                let marker = EventMarker {
                    name: *name,
                    location: CallsiteLocation::new(&mut profile, callsite),
                    parent_span_id: event.parent_id.map(|id| id.to_u64()),
                    thread_id: event.thread_id.to_usize(),
                    memory_delta,
                };

                let marker = profile.add_marker(
                    *thread_handle,
                    fxprof_processed_profile::MarkerTiming::Instant(timestamp),
                    marker,
                );
                profile.set_marker_stack(*thread_handle, marker, stack);

                last_timestamp = timestamp;
            }
            Entry::SpanClose(SpanClose { id, time }) => {
                spans.remove(&id);
                last_timestamp = to_timestamp(time);
            }
        }
    }

    Ok(profile)
}

struct MemoryCounterHandles {
    usage: CounterHandle,
}

impl MemoryCounterHandles {
    fn new(profile: &mut Profile, main: ProcessHandle) -> Self {
        let usage =
            profile.add_counter(main, "mimmalloc", "Memory", "Amount of memory currently in use");
        Self { usage }
    }
}

fn add_memory_samples(
    profile: &mut Profile,
    main: ProcessHandle,
    memory: Option<MemoryStats>,
    last_timestamp: Timestamp,
    memory_counters: &mut Option<MemoryCounterHandles>,
    last_memory: &mut MemoryStats,
) -> Option<MemoryStats> {
    let stats = memory?;

    let memory_counters =
        memory_counters.get_or_insert_with(|| MemoryCounterHandles::new(profile, main));

    profile.add_counter_sample(
        memory_counters.usage,
        last_timestamp,
        stats.resident as f64 - last_memory.resident as f64,
        0,
    );

    let delta = stats.checked_sub(*last_memory);
    *last_memory = stats;
    delta
}

fn to_timestamp(time: std::time::Duration) -> Timestamp {
    Timestamp::from_nanos_since_reference(time.as_nanos() as u64)
}

fn make_frames(
    span: NewSpan,
    spans: &HashMap<SpanId, (NewSpan, SpanStatus)>,
    calls: &HashMap<ResourceId, (NewCallsite, StringHandle)>,
    subcategory: CategoryPairHandle,
) -> Vec<FrameInfo> {
    let mut frames = Vec::new();
    let mut current_span = span;
    loop {
        let frame = make_frame(current_span, calls, subcategory);
        frames.push(frame);
        if let Some(parent) = current_span.parent_id {
            current_span = spans.get(&parent).unwrap().0;
        } else {
            break;
        }
    }
    frames
}

fn make_frame(
    span: NewSpan,
    calls: &HashMap<ResourceId, (NewCallsite, StringHandle)>,
    subcategory: CategoryPairHandle,
) -> FrameInfo {
    let (_, call) = calls.get(&span.call_id).unwrap();
    FrameInfo { frame: Frame::Label(*call), category_pair: subcategory, flags: FrameFlags::empty() }
}

#[derive(Debug, Clone, Copy)]
enum SpanStatus {
    Outside,
    Inside { time: std::time::Duration, memory: Option<MemoryStats> },
}

/// The source location of a callsite, with its strings interned in the profile.
struct CallsiteLocation {
    filename: StringHandle,
    line: Option<u32>,
    module_path: StringHandle,
}

impl CallsiteLocation {
    fn new(profile: &mut Profile, callsite: &NewCallsite) -> Self {
        Self {
            filename: profile.intern_string(callsite.file.as_deref().unwrap_or_default()),
            line: callsite.line,
            module_path: profile.intern_string(callsite.module_path.as_deref().unwrap_or_default()),
        }
    }
}

/// The value of a number field that has no value: it is written as `null`.
fn optional_number(value: Option<f64>) -> f64 {
    value.unwrap_or(f64::NAN)
}

const RESIDENT_LABEL: &str =
    "Resident set size, measured in bytes while this function was executing";

const fn field(
    key: &'static str,
    label: &'static str,
    format: MarkerFieldFormat,
    flags: MarkerFieldFlags,
) -> StaticSchemaMarkerField {
    StaticSchemaMarkerField { key, label, format, flags }
}

const LOCATIONS: MarkerLocations = MarkerLocations::MARKER_TABLE
    .union(MarkerLocations::MARKER_CHART)
    .union(MarkerLocations::TIMELINE_OVERVIEW);

struct SpanMarker {
    name: StringHandle,
    location: CallsiteLocation,
    span_id: u64,
    thread_id: usize,
    memory_delta: Option<MemoryStats>,
}

impl StaticSchemaMarker for SpanMarker {
    const UNIQUE_MARKER_TYPE_NAME: &'static str = "span";
    const LOCATIONS: MarkerLocations = LOCATIONS;
    const TOOLTIP_LABEL: Option<&'static str> =
        Some("{marker.name} - {marker.data.filename}:{marker.data.line}");
    const TABLE_LABEL: Option<&'static str> = Some("{marker.data.filename}:{marker.data.line}");
    // `string_field_value` and `number_field_value` receive the index of a field in this list.
    const FIELDS: &'static [StaticSchemaMarkerField] = &[
        field("filename", "File name", MarkerFieldFormat::FilePath, MarkerFieldFlags::SEARCHABLE),
        field("line", "Line", MarkerFieldFormat::Integer, MarkerFieldFlags::SEARCHABLE),
        field(
            "module_path",
            "Module path",
            MarkerFieldFormat::String,
            MarkerFieldFlags::SEARCHABLE,
        ),
        field("span_id", "Span ID", MarkerFieldFormat::Integer, MarkerFieldFlags::SEARCHABLE),
        field("thread_id", "Thread ID", MarkerFieldFormat::Integer, MarkerFieldFlags::SEARCHABLE),
        field("resident", RESIDENT_LABEL, MarkerFieldFormat::Bytes, MarkerFieldFlags::empty()),
    ];

    fn name(&self, _profile: &mut Profile) -> StringHandle {
        self.name
    }

    fn category(&self, _profile: &mut Profile) -> CategoryHandle {
        CategoryHandle::OTHER
    }

    fn string_field_value(&self, field_index: u32) -> StringHandle {
        match field_index {
            0 => self.location.filename,
            2 => self.location.module_path,
            _ => unreachable!("not a string field"),
        }
    }

    fn number_field_value(&self, field_index: u32) -> f64 {
        match field_index {
            1 => optional_number(self.location.line.map(f64::from)),
            3 => self.span_id as f64,
            4 => self.thread_id as f64,
            5 => optional_number(self.memory_delta.map(|stats| stats.resident as f64)),
            _ => unreachable!("not a number field"),
        }
    }
}

struct EventMarker {
    name: StringHandle,
    location: CallsiteLocation,
    parent_span_id: Option<u64>,
    thread_id: usize,
    memory_delta: Option<MemoryStats>,
}

impl StaticSchemaMarker for EventMarker {
    const UNIQUE_MARKER_TYPE_NAME: &'static str = "tracing-event";
    const LOCATIONS: MarkerLocations = LOCATIONS;
    const TOOLTIP_LABEL: Option<&'static str> =
        Some("{marker.name} - {marker.data.filename}:{marker.data.line}");
    const TABLE_LABEL: Option<&'static str> = Some("{marker.data.filename}:{marker.data.line}");
    // `string_field_value` and `number_field_value` receive the index of a field in this list.
    const FIELDS: &'static [StaticSchemaMarkerField] = &[
        field("filename", "File name", MarkerFieldFormat::FilePath, MarkerFieldFlags::SEARCHABLE),
        field("line", "Line", MarkerFieldFormat::Integer, MarkerFieldFlags::SEARCHABLE),
        field(
            "module_path",
            "Module path",
            MarkerFieldFormat::String,
            MarkerFieldFlags::SEARCHABLE,
        ),
        field(
            "parent_span_id",
            "Parent Span ID",
            MarkerFieldFormat::Integer,
            MarkerFieldFlags::SEARCHABLE,
        ),
        field("thread_id", "Thread ID", MarkerFieldFormat::Integer, MarkerFieldFlags::SEARCHABLE),
        field("resident", RESIDENT_LABEL, MarkerFieldFormat::Bytes, MarkerFieldFlags::empty()),
    ];

    fn name(&self, _profile: &mut Profile) -> StringHandle {
        self.name
    }

    fn category(&self, _profile: &mut Profile) -> CategoryHandle {
        CategoryHandle::OTHER
    }

    fn string_field_value(&self, field_index: u32) -> StringHandle {
        match field_index {
            0 => self.location.filename,
            2 => self.location.module_path,
            _ => unreachable!("not a string field"),
        }
    }

    fn number_field_value(&self, field_index: u32) -> f64 {
        match field_index {
            1 => optional_number(self.location.line.map(f64::from)),
            3 => optional_number(self.parent_span_id.map(|id| id as f64)),
            4 => self.thread_id as f64,
            5 => optional_number(self.memory_delta.map(|stats| stats.resident as f64)),
            _ => unreachable!("not a number field"),
        }
    }
}
