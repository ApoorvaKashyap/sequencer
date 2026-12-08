use crate::config::{AppConfig, SlotType, Strictness, TimeSlotConfig};
use crate::task::Task;
use chrono::{Datelike, Duration, Local, NaiveDateTime, NaiveTime, TimeZone, Timelike, Weekday};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// Grid resolution in minutes (5-minute steps allow exact 5m buffers and 15m min chunks).
const STEP_MINUTES: i64 = 5;
/// Default planning horizon in days.
const HORIZON_DAYS: i64 = 14;

/// A concrete scheduled time block assigned to a task (or a chunk of a split task).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScheduledSlot {
    pub id: String,
    pub task_id: String,
    pub start_time: NaiveDateTime,
    pub end_time: NaiveDateTime,
    pub chunk_index: u32,
    pub gcal_event_id: Option<String>,
    pub has_soft_warning: bool,
    pub warning_reason: Option<String>,
}

/// An external protected event (e.g., a Google Calendar meeting not owned by Sequencer).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtectedBlock {
    pub title: String,
    pub start_time: NaiveDateTime,
    pub end_time: NaiveDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffKind {
    Added,
    Moved,
    ResizedOrSplit,
    Deferred,
}

/// Human-readable change entry shown in the Reshuffle Preview screen and CLI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleDiff {
    pub task_id: String,
    pub task_description: String,
    pub kind: DiffKind,
    pub old_summary: Option<String>,
    pub new_summary: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleWarning {
    pub task_id: String,
    pub task_description: String,
    pub message: String,
}

/// Output of the scheduling engine—presented to the user before committing to SQLite/GCal.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleProposal {
    pub slots: Vec<ScheduledSlot>,
    pub diffs: Vec<ScheduleDiff>,
    pub warnings: Vec<ScheduleWarning>,
}

/// Compact, allocation-free availability state for a 5-minute grid cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CellState {
    /// Free and matches all hard & soft constraints.
    Ideal,
    /// Free, respects hard constraints, but violates one or more soft constraints.
    Soft,
    /// Cannot be scheduled (hard-blocked, protected event, DST gap, or already occupied).
    Blocked,
}

struct CompiledTimeSlot<'a> {
    name: &'a str,
    weekday_mask: u8,
    start: NaiveTime,
    end: NaiveTime,
    slot_type: &'a SlotType,
    context_filter: Option<&'a str>,
    strictness: &'a Strictness,
}

impl<'a> CompiledTimeSlot<'a> {
    fn compile_all(slots: &'a [TimeSlotConfig]) -> Vec<Self> {
        slots
            .iter()
            .filter_map(|slot| {
                let (start, end) = slot.time_bounds().ok()?;
                let days = slot.active_weekdays().ok()?;
                let mut weekday_mask = 0u8;
                for d in days {
                    weekday_mask |= weekday_bit(d);
                }
                Some(Self {
                    name: &slot.name,
                    weekday_mask,
                    start,
                    end,
                    slot_type: &slot.slot_type,
                    context_filter: slot.context_filter.as_deref(),
                    strictness: &slot.strictness,
                })
            })
            .collect()
    }

    #[inline]
    fn matches(&self, t: NaiveTime, day_bit: u8, prev_day_bit: u8) -> bool {
        if self.start <= self.end {
            (self.weekday_mask & day_bit) != 0 && t >= self.start && t < self.end
        } else {
            ((self.weekday_mask & day_bit) != 0 && t >= self.start)
                || ((self.weekday_mask & prev_day_bit) != 0 && t < self.end)
        }
    }
}

#[derive(Clone, Copy)]
struct GridCellMeta {
    time: NaiveTime,
    day_bit: u8,
    prev_day_bit: u8,
    base_blocked: bool,
}

#[inline]
fn weekday_bit(day: Weekday) -> u8 {
    1u8 << day.num_days_from_monday()
}

#[inline]
fn prev_weekday_bit(day_bit: u8) -> u8 {
    if day_bit == 1 {
        1u8 << 6
    } else {
        day_bit >> 1
    }
}

pub struct Scheduler<'a> {
    config: &'a AppConfig,
}

impl<'a> Scheduler<'a> {
    pub fn new(config: &'a AppConfig) -> Self {
        Self { config }
    }

    /// Computes a proposed schedule for all open tasks, respecting protected events,
    /// configured time slots, priorities, deadlines, and chunking rules.
    pub fn propose_schedule(
        &self,
        tasks: &[Task],
        existing_slots: &[ScheduledSlot],
        protected_blocks: &[ProtectedBlock],
        now: NaiveDateTime,
    ) -> ScheduleProposal {
        let open_tasks: Vec<&Task> = tasks.iter().filter(|t| !t.completed).collect();
        let task_by_id: HashMap<&str, &Task> =
            open_tasks.iter().map(|t| (t.id.as_str(), *t)).collect();
        let grid_start = round_up_to_step(now, STEP_MINUTES);
        let total_steps = ((HORIZON_DAYS * 24 * 60) / STEP_MINUTES) as usize;

        // Precompile recurring config slots and precompute static grid metadata once per proposal.
        let compiled_slots = CompiledTimeSlot::compile_all(&self.config.time_slots);
        let mut protected_mask = vec![false; total_steps];
        for block in protected_blocks {
            mark_interval_occupied(
                &mut protected_mask,
                grid_start,
                block.start_time,
                block.end_time,
            );
        }

        let grid_meta: Vec<GridCellMeta> = (0..total_steps)
            .map(|idx| {
                let dt = grid_start + Duration::minutes((idx as i64) * STEP_MINUTES);
                let time = dt.time();
                let day_bit = weekday_bit(dt.weekday());
                let prev_day_bit = prev_weekday_bit(day_bit);
                let mut base_blocked =
                    protected_mask[idx] || Local.from_local_datetime(&dt).earliest().is_none();
                if !base_blocked {
                    for slot in &compiled_slots {
                        if *slot.slot_type == SlotType::Blocked
                            && *slot.strictness == Strictness::Hard
                            && slot.matches(time, day_bit, prev_day_bit)
                        {
                            base_blocked = true;
                            break;
                        }
                    }
                }
                GridCellMeta {
                    time,
                    day_bit,
                    prev_day_bit,
                    base_blocked,
                }
            })
            .collect();

        // Track effective priorities so deadline-endangered tasks can be bumped iteratively.
        let mut effective_priorities: HashMap<String, char> = open_tasks
            .iter()
            .map(|t| (t.id.clone(), t.priority.unwrap_or('['))) // '[' sorts right after 'Z'
            .collect();

        let mut bump_warnings: Vec<ScheduleWarning> = Vec::new();
        let mut final_slots: Vec<ScheduledSlot> = Vec::new();
        let mut final_warnings: Vec<ScheduleWarning> = Vec::new();

        // Allow up to 6 priority-bump passes to resolve deadline pressure without infinite loops.
        for _pass in 0..6 {
            let (slots, warnings, missed_deadline_ids) = self.run_single_pass(
                &open_tasks,
                &effective_priorities,
                &compiled_slots,
                &grid_meta,
                grid_start,
            );

            final_slots = slots;
            final_warnings = warnings;

            if missed_deadline_ids.is_empty() {
                break;
            }

            let mut any_bumped = false;
            for task_id in missed_deadline_ids {
                if let Some(prio) = effective_priorities.get_mut(&task_id) {
                    if *prio > 'A' {
                        let new_prio = if *prio == '[' {
                            'Z'
                        } else {
                            ((*prio as u8) - 1) as char
                        };
                        *prio = new_prio;
                        any_bumped = true;

                        if let Some(t) = task_by_id.get(task_id.as_str()) {
                            bump_warnings.push(ScheduleWarning {
                                task_id: t.id.clone(),
                                task_description: t.description.clone(),
                                message: format!(
                                    "Bumped effective priority to ({}) to try to meet deadline {}",
                                    new_prio,
                                    t.due_date
                                        .map(|d| d.format("%Y-%m-%d").to_string())
                                        .unwrap_or_default()
                                ),
                            });
                        }
                    }
                }
            }

            if !any_bumped {
                break;
            }
        }

        let mut all_warnings = bump_warnings;
        all_warnings.extend(final_warnings);

        let diffs = compute_diffs(&open_tasks, existing_slots, &final_slots, now);

        ScheduleProposal {
            slots: final_slots,
            diffs,
            warnings: all_warnings,
        }
    }

    /// Executes one greedy priority-ordered scheduling pass over the precomputed time grid.
    fn run_single_pass(
        &self,
        open_tasks: &[&Task],
        effective_priorities: &HashMap<String, char>,
        compiled_slots: &[CompiledTimeSlot<'_>],
        grid_meta: &[GridCellMeta],
        grid_start: NaiveDateTime,
    ) -> (Vec<ScheduledSlot>, Vec<ScheduleWarning>, Vec<String>) {
        let total_steps = grid_meta.len();
        // Sort: effective priority ASC ('A' first) -> due_date ASC -> created_date ASC
        let mut sorted: Vec<&Task> = open_tasks.to_vec();
        sorted.sort_by(|a, b| {
            let pa = effective_priorities.get(&a.id).copied().unwrap_or('[');
            let pb = effective_priorities.get(&b.id).copied().unwrap_or('[');
            pa.cmp(&pb)
                .then_with(|| a.due_date.is_none().cmp(&b.due_date.is_none()))
                .then_with(|| a.due_date.cmp(&b.due_date))
                .then_with(|| a.created_date.cmp(&b.created_date))
        });

        let mut occupied: Vec<bool> = grid_meta.iter().map(|m| m.base_blocked).collect();
        let mut scratch_occupied = vec![false; total_steps];
        let mut cell_states = vec![CellState::Blocked; total_steps];

        let buffer_steps =
            ((self.config.general.default_buffer_minutes as i64) + STEP_MINUTES - 1) / STEP_MINUTES;
        let global_min_chunk = self.config.general.default_min_chunk_minutes.max(5);

        let mut scheduled_slots = Vec::new();
        let mut warnings = Vec::new();
        let mut missed_deadline_ids = Vec::new();

        for task in sorted {
            let total_needed_steps =
                ((task.duration_minutes as i64) + STEP_MINUTES - 1) / STEP_MINUTES;
            if total_needed_steps <= 0 {
                continue;
            }

            let min_chunk_mins = task.min_chunk_minutes.unwrap_or(global_min_chunk).max(5);
            let min_chunk_steps = if task.is_splittable {
                (((min_chunk_mins as i64) + STEP_MINUTES - 1) / STEP_MINUTES)
                    .min(total_needed_steps)
            } else {
                total_needed_steps
            };

            // Calculate max chunk size based on remaining duration and days until deadline.
            let paced_max_steps = match (task.is_splittable, task.due_date) {
                (true, Some(due)) => {
                    let days_until_due =
                        ((due - grid_start.date()).num_days().max(0) + 1).min(HORIZON_DAYS);
                    if days_until_due > 1 {
                        ((total_needed_steps + days_until_due - 1) / days_until_due)
                            .max(min_chunk_steps)
                            .min(total_needed_steps)
                    } else {
                        total_needed_steps
                    }
                }
                _ => total_needed_steps,
            };

            for idx in 0..total_steps {
                cell_states[idx] = if occupied[idx] {
                    CellState::Blocked
                } else {
                    evaluate_cell_state(&grid_meta[idx], task, compiled_slots)
                };
            }

            let mut remaining = total_needed_steps;
            let mut task_chunks: Vec<(usize, usize, bool)> = Vec::new();
            let buf_usize = buffer_steps.max(0) as usize;

            let mark_chunks = |dst: &mut [bool], base: &[bool], chunks: &[(usize, usize, bool)]| {
                dst.copy_from_slice(base);
                for &(s, l, _) in chunks {
                    let end = (s + l + buf_usize).min(total_steps);
                    dst[s..end].fill(true);
                }
            };

            if paced_max_steps < total_needed_steps {
                // Tier 0 paced across days until deadline
                remaining = allocate_runs(
                    &cell_states,
                    &occupied,
                    grid_meta,
                    remaining,
                    min_chunk_steps,
                    paced_max_steps,
                    true,
                    task.is_splittable,
                    false,
                    &mut task_chunks,
                );
                // Tier 0 uncapped fallback within ideal slots if paced spread didn't fit everything
                if remaining > 0 {
                    mark_chunks(&mut scratch_occupied, &occupied, &task_chunks);
                    remaining = allocate_runs(
                        &cell_states,
                        &scratch_occupied,
                        grid_meta,
                        remaining,
                        min_chunk_steps,
                        total_needed_steps,
                        false,
                        task.is_splittable,
                        false,
                        &mut task_chunks,
                    );
                }
            } else {
                remaining = allocate_runs(
                    &cell_states,
                    &occupied,
                    grid_meta,
                    remaining,
                    min_chunk_steps,
                    total_needed_steps,
                    false,
                    task.is_splittable,
                    false,
                    &mut task_chunks,
                );
            }

            // Tier 1: Allow soft constraint violations if anything remains
            if remaining > 0 {
                if paced_max_steps < total_needed_steps {
                    mark_chunks(&mut scratch_occupied, &occupied, &task_chunks);
                    remaining = allocate_runs(
                        &cell_states,
                        &scratch_occupied,
                        grid_meta,
                        remaining,
                        min_chunk_steps,
                        paced_max_steps,
                        true,
                        task.is_splittable,
                        true,
                        &mut task_chunks,
                    );
                }
                if remaining > 0 {
                    mark_chunks(&mut scratch_occupied, &occupied, &task_chunks);
                    remaining = allocate_runs(
                        &cell_states,
                        &scratch_occupied,
                        grid_meta,
                        remaining,
                        min_chunk_steps,
                        total_needed_steps,
                        false,
                        task.is_splittable,
                        true,
                        &mut task_chunks,
                    );
                }
            }

            task_chunks.sort_by_key(|c| c.0);

            for (chunk_idx, &(start_idx, len, has_soft)) in task_chunks.iter().enumerate() {
                let end_with_buffer = (start_idx + len + buffer_steps as usize).min(total_steps);
                occupied[start_idx..end_with_buffer].fill(true);

                let start_time = grid_start + Duration::minutes((start_idx as i64) * STEP_MINUTES);
                let end_time =
                    grid_start + Duration::minutes(((start_idx + len) as i64) * STEP_MINUTES);

                let soft_reason = if has_soft {
                    collect_soft_reasons(
                        &grid_meta[start_idx..(start_idx + len)],
                        &cell_states[start_idx..(start_idx + len)],
                        task,
                        compiled_slots,
                    )
                } else {
                    None
                };

                if let Some(ref reason) = soft_reason {
                    warnings.push(ScheduleWarning {
                        task_id: task.id.clone(),
                        task_description: task.description.clone(),
                        message: format!(
                            "Soft constraint warning ({} - {}): {}",
                            start_time.format("%a %H:%M"),
                            end_time.format("%H:%M"),
                            reason
                        ),
                    });
                }

                scheduled_slots.push(ScheduledSlot {
                    id: Uuid::new_v4().to_string(),
                    task_id: task.id.clone(),
                    start_time,
                    end_time,
                    chunk_index: chunk_idx as u32,
                    gcal_event_id: None,
                    has_soft_warning: soft_reason.is_some(),
                    warning_reason: soft_reason,
                });
            }

            if remaining > 0 {
                warnings.push(ScheduleWarning {
                    task_id: task.id.clone(),
                    task_description: task.description.clone(),
                    message: format!(
                        "Could not fit {}m within the {}-day horizon",
                        remaining * STEP_MINUTES,
                        HORIZON_DAYS
                    ),
                });
                if task.due_date.is_some() {
                    missed_deadline_ids.push(task.id.clone());
                }
            } else if let Some(due) = task.due_date {
                let deadline_dt = due.and_hms_opt(23, 59, 59).unwrap();
                let last_end = task_chunks.last().map(|(s, l, _)| {
                    grid_start + Duration::minutes(((*s + *l) as i64) * STEP_MINUTES)
                });
                if let Some(end_dt) = last_end {
                    if end_dt > deadline_dt {
                        missed_deadline_ids.push(task.id.clone());
                        warnings.push(ScheduleWarning {
                            task_id: task.id.clone(),
                            task_description: task.description.clone(),
                            message: format!(
                                "Scheduled end ({}) is past due date {}",
                                end_dt.format("%Y-%m-%d %H:%M"),
                                due.format("%Y-%m-%d")
                            ),
                        });
                    }
                }
            }
        }

        (scheduled_slots, warnings, missed_deadline_ids)
    }
}

/// Finds contiguous runs of acceptable cells and allocates up to `remaining` steps.
#[allow(clippy::too_many_arguments)]
fn allocate_runs(
    availability: &[CellState],
    occupied: &[bool],
    grid_meta: &[GridCellMeta],
    mut remaining: i64,
    min_chunk_steps: i64,
    max_chunk_steps: i64,
    one_per_day: bool,
    is_splittable: bool,
    allow_soft: bool,
    out_chunks: &mut Vec<(usize, usize, bool)>,
) -> i64 {
    let mut i = 0;
    let n = availability.len();

    while i < n && remaining > 0 {
        let is_usable = |idx: usize| -> bool {
            if occupied[idx] {
                return false;
            }
            match availability[idx] {
                CellState::Ideal => true,
                CellState::Soft => allow_soft,
                CellState::Blocked => false,
            }
        };

        if !is_usable(i) {
            i += 1;
            continue;
        }

        let run_start = i;
        while i < n && is_usable(i) {
            i += 1;
        }
        let run_len = (i - run_start) as i64;

        let needed = if is_splittable {
            min_chunk_steps.min(remaining)
        } else {
            remaining
        };

        if run_len >= needed {
            let cap = if is_splittable {
                remaining.min(max_chunk_steps.max(min_chunk_steps))
            } else {
                remaining
            };
            let take = run_len.min(cap) as usize;
            let has_soft = availability[run_start..(run_start + take)].contains(&CellState::Soft);
            out_chunks.push((run_start, take, has_soft));
            remaining -= take as i64;

            if one_per_day && remaining > 0 {
                let t = grid_meta[run_start].time;
                let mins_into_day = (t.hour() as i64) * 60 + (t.minute() as i64);
                let steps_to_next_day =
                    (((24 * 60 - mins_into_day) + STEP_MINUTES - 1) / STEP_MINUTES).max(1) as usize;
                i = i.max(run_start + steps_to_next_day);
            }
        }
    }

    remaining
}

/// Evaluates whether a specific 5-minute grid cell is Ideal, Soft, or Blocked without heap allocations.
fn evaluate_cell_state(
    meta: &GridCellMeta,
    task: &Task,
    compiled_slots: &[CompiledTimeSlot<'_>],
) -> CellState {
    if meta.base_blocked {
        return CellState::Blocked;
    }

    let mut is_soft = false;
    for slot in compiled_slots {
        if !slot.matches(meta.time, meta.day_bit, meta.prev_day_bit) {
            continue;
        }
        match slot.slot_type {
            SlotType::Blocked => match slot.strictness {
                Strictness::Hard => return CellState::Blocked,
                Strictness::Soft => is_soft = true,
            },
            SlotType::Context => {
                if let Some(required_ctx) = slot.context_filter {
                    let has_ctx = task
                        .contexts
                        .iter()
                        .any(|c| c.eq_ignore_ascii_case(required_ctx));
                    if !has_ctx {
                        match slot.strictness {
                            Strictness::Hard => return CellState::Blocked,
                            Strictness::Soft => is_soft = true,
                        }
                    }
                }
            }
            SlotType::Available => {}
        }
    }

    if !is_soft {
        if let Some(win) = task.preferred_window {
            let t = meta.time;
            let in_window = if win.start <= win.end {
                t >= win.start && t < win.end
            } else {
                t >= win.start || t < win.end
            };
            if !in_window {
                is_soft = true;
            }
        }
    }

    if is_soft {
        CellState::Soft
    } else {
        CellState::Ideal
    }
}

/// Formats human-readable soft-constraint reasons lazily only for chunks actually allocated.
fn collect_soft_reasons(
    metas: &[GridCellMeta],
    states: &[CellState],
    task: &Task,
    compiled_slots: &[CompiledTimeSlot<'_>],
) -> Option<String> {
    let mut chunk_reasons: Vec<String> = Vec::new();
    let mut cell_reasons: Vec<String> = Vec::new();

    for (meta, &state) in metas.iter().zip(states.iter()) {
        if state != CellState::Soft {
            continue;
        }
        cell_reasons.clear();

        for slot in compiled_slots {
            if !slot.matches(meta.time, meta.day_bit, meta.prev_day_bit) {
                continue;
            }
            match slot.slot_type {
                SlotType::Blocked if *slot.strictness == Strictness::Soft => {
                    cell_reasons.push(format!("inside soft-blocked slot '{}'", slot.name));
                }
                SlotType::Context if *slot.strictness == Strictness::Soft => {
                    if let Some(required_ctx) = slot.context_filter {
                        let has_ctx = task
                            .contexts
                            .iter()
                            .any(|c| c.eq_ignore_ascii_case(required_ctx));
                        if !has_ctx {
                            cell_reasons
                                .push(format!("slot '{}' prefers @{}", slot.name, required_ctx));
                        }
                    }
                }
                _ => {}
            }
        }

        if let Some(win) = task.preferred_window {
            let t = meta.time;
            let in_window = if win.start <= win.end {
                t >= win.start && t < win.end
            } else {
                t >= win.start || t < win.end
            };
            if !in_window {
                cell_reasons.push(format!(
                    "outside preferred window {}-{}",
                    win.start.format("%H:%M"),
                    win.end.format("%H:%M")
                ));
            }
        }

        if !cell_reasons.is_empty() {
            let joined = cell_reasons.join(", ");
            if !chunk_reasons.contains(&joined) {
                chunk_reasons.push(joined);
            }
        }
    }

    if chunk_reasons.is_empty() {
        None
    } else {
        Some(chunk_reasons.join("; "))
    }
}

fn round_up_to_step(dt: NaiveDateTime, step_mins: i64) -> NaiveDateTime {
    let total_mins = (dt.hour() as i64) * 60 + (dt.minute() as i64);
    let rem = total_mins % step_mins;
    let add_mins = if rem == 0 && dt.second() == 0 {
        0
    } else {
        step_mins - rem
    };
    let base = dt
        .date()
        .and_hms_opt(dt.hour(), dt.minute(), 0)
        .unwrap_or(dt);
    base + Duration::minutes(add_mins)
}

fn mark_interval_occupied(
    occupied: &mut [bool],
    grid_start: NaiveDateTime,
    start: NaiveDateTime,
    end: NaiveDateTime,
) {
    if end <= grid_start {
        return;
    }
    let start_offset = (start - grid_start).num_minutes().max(0);
    let end_offset = (end - grid_start).num_minutes().max(0);

    let start_idx = (start_offset / STEP_MINUTES) as usize;
    let end_idx = ((end_offset + STEP_MINUTES - 1) / STEP_MINUTES) as usize;

    let len = occupied.len();
    let start_idx = start_idx.min(len);
    let end_idx = end_idx.min(len);
    if start_idx < end_idx {
        occupied[start_idx..end_idx].fill(true);
    }
}

/// Compares previous slots against proposed slots to generate a clear reshuffle diff with reasoning.
fn compute_diffs(
    open_tasks: &[&Task],
    old_slots: &[ScheduledSlot],
    new_slots: &[ScheduledSlot],
    now: NaiveDateTime,
) -> Vec<ScheduleDiff> {
    let mut old_by_task: HashMap<&str, Vec<&ScheduledSlot>> = HashMap::new();
    for s in old_slots {
        old_by_task.entry(&s.task_id).or_default().push(s);
    }

    let mut new_by_task: HashMap<&str, Vec<&ScheduledSlot>> = HashMap::new();
    for s in new_slots {
        new_by_task.entry(&s.task_id).or_default().push(s);
    }

    let mut diffs = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();

    for task in open_tasks {
        seen.insert(&task.id);
        let old_list = old_by_task.get(task.id.as_str());
        let new_list = new_by_task.get(task.id.as_str());

        match (old_list, new_list) {
            (None, Some(new_s)) => {
                let reason = if new_s.len() > 1 {
                    format!("Newly scheduled (split into {} chunks)", new_s.len())
                } else {
                    "Newly scheduled in earliest available slot".to_string()
                };
                diffs.push(ScheduleDiff {
                    task_id: task.id.clone(),
                    task_description: task.description.clone(),
                    kind: DiffKind::Added,
                    old_summary: None,
                    new_summary: Some(format_slots_summary(new_s)),
                    reason,
                });
            }
            (Some(old_s), None) => {
                diffs.push(ScheduleDiff {
                    task_id: task.id.clone(),
                    task_description: task.description.clone(),
                    kind: DiffKind::Deferred,
                    old_summary: Some(format_slots_summary(old_s)),
                    new_summary: None,
                    reason:
                        "Deferred: no available slot within horizon after higher-priority tasks"
                            .to_string(),
                });
            }
            (Some(old_s), Some(new_s)) => {
                let same = old_s.len() == new_s.len()
                    && old_s
                        .iter()
                        .zip(new_s.iter())
                        .all(|(a, b)| a.start_time == b.start_time && a.end_time == b.end_time);

                if !same {
                    let had_expired = old_s.iter().any(|s| s.end_time < now);
                    let (kind, reason) = if had_expired {
                        (
                            DiffKind::Moved,
                            "Rescheduled expired slot that was not marked complete".to_string(),
                        )
                    } else if old_s.len() != new_s.len() {
                        (
                            DiffKind::ResizedOrSplit,
                            format!(
                                "Re-chunked ({} -> {} blocks) to fit around higher-priority tasks",
                                old_s.len(),
                                new_s.len()
                            ),
                        )
                    } else {
                        (
                            DiffKind::Moved,
                            "Moved to accommodate higher-priority tasks or updated constraints"
                                .to_string(),
                        )
                    };

                    diffs.push(ScheduleDiff {
                        task_id: task.id.clone(),
                        task_description: task.description.clone(),
                        kind,
                        old_summary: Some(format_slots_summary(old_s)),
                        new_summary: Some(format_slots_summary(new_s)),
                        reason,
                    });
                }
            }
            (None, None) => {}
        }
    }

    diffs
}

fn format_slots_summary(slots: &[&ScheduledSlot]) -> String {
    slots
        .iter()
        .map(|s| {
            format!(
                "{} {}-{}",
                s.start_time.format("%a %m-%d"),
                s.start_time.format("%H:%M"),
                s.end_time.format("%H:%M")
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::TaskSource;
    use chrono::{NaiveDate, NaiveTime};

    fn sample_config() -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.general.default_buffer_minutes = 0;
        cfg.general.default_min_chunk_minutes = 15;
        cfg.time_slots.push(TimeSlotConfig {
            name: "sleep".to_string(),
            days: "Mon-Sun".to_string(),
            start: "23:00".to_string(),
            end: "07:00".to_string(),
            slot_type: SlotType::Blocked,
            context_filter: None,
            strictness: Strictness::Hard,
        });
        cfg
    }

    #[test]
    fn respects_hard_sleep_block_and_priority_order() {
        let cfg = sample_config();
        let scheduler = Scheduler::new(&cfg);

        let low = Task::parse_todo_line("(C) Low priority task dur:1h", TaskSource::Cli).unwrap();
        let high = Task::parse_todo_line("(A) Urgent task dur:1h", TaskSource::Cli).unwrap();

        let now = NaiveDate::from_ymd_opt(2026, 12, 7)
            .unwrap()
            .and_hms_opt(6, 0, 0)
            .unwrap();

        let proposal = scheduler.propose_schedule(&[low.clone(), high.clone()], &[], &[], now);

        assert_eq!(proposal.slots.len(), 2);
        let high_slot = proposal
            .slots
            .iter()
            .find(|s| s.task_id == high.id)
            .unwrap();
        let low_slot = proposal.slots.iter().find(|s| s.task_id == low.id).unwrap();

        assert_eq!(
            high_slot.start_time.time(),
            NaiveTime::from_hms_opt(7, 0, 0).unwrap()
        );
        assert_eq!(
            high_slot.end_time.time(),
            NaiveTime::from_hms_opt(8, 0, 0).unwrap()
        );
        assert_eq!(
            low_slot.start_time.time(),
            NaiveTime::from_hms_opt(8, 0, 0).unwrap()
        );
    }

    #[test]
    fn splits_long_task_around_protected_calendar_meeting() {
        let cfg = sample_config();
        let scheduler = Scheduler::new(&cfg);

        let task =
            Task::parse_todo_line("(A) Deep work dur:2h split:yes", TaskSource::Cli).unwrap();
        let now = NaiveDate::from_ymd_opt(2026, 12, 7)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();

        let meeting = ProtectedBlock {
            title: "Team Standup".to_string(),
            start_time: NaiveDate::from_ymd_opt(2026, 12, 7)
                .unwrap()
                .and_hms_opt(10, 0, 0)
                .unwrap(),
            end_time: NaiveDate::from_ymd_opt(2026, 12, 7)
                .unwrap()
                .and_hms_opt(11, 0, 0)
                .unwrap(),
        };

        let proposal = scheduler.propose_schedule(&[task], &[], &[meeting], now);
        assert_eq!(proposal.slots.len(), 2);
        assert_eq!(
            proposal.slots[0].start_time.time(),
            NaiveTime::from_hms_opt(9, 0, 0).unwrap()
        );
        assert_eq!(
            proposal.slots[0].end_time.time(),
            NaiveTime::from_hms_opt(10, 0, 0).unwrap()
        );
        assert_eq!(
            proposal.slots[1].start_time.time(),
            NaiveTime::from_hms_opt(11, 0, 0).unwrap()
        );
        assert_eq!(
            proposal.slots[1].end_time.time(),
            NaiveTime::from_hms_opt(12, 0, 0).unwrap()
        );
    }

    #[test]
    fn collects_lazy_soft_constraint_warning_when_fallback_needed() {
        let mut cfg = sample_config();
        cfg.time_slots.push(TimeSlotConfig {
            name: "work".to_string(),
            days: "Mon-Sun".to_string(),
            start: "07:00".to_string(),
            end: "23:00".to_string(),
            slot_type: SlotType::Context,
            context_filter: Some("work".to_string()),
            strictness: Strictness::Soft,
        });
        let scheduler = Scheduler::new(&cfg);
        let task = Task::parse_todo_line("(A) Errand @home dur:30m", TaskSource::Cli).unwrap();
        let now = NaiveDate::from_ymd_opt(2026, 12, 7)
            .unwrap()
            .and_hms_opt(8, 0, 0)
            .unwrap();

        let proposal = scheduler.propose_schedule(&[task], &[], &[], now);
        assert_eq!(proposal.slots.len(), 1);
        assert!(proposal.slots[0].has_soft_warning);
        assert!(proposal.slots[0]
            .warning_reason
            .as_deref()
            .unwrap()
            .contains("prefers @work"));
    }

    #[test]
    fn paces_splittable_task_chunks_based_on_deadline() {
        let cfg = sample_config();
        let scheduler = Scheduler::new(&cfg);
        let task = Task::parse_todo_line(
            "(A) Big project dur:4h split:yes due:2026-12-10",
            TaskSource::Cli,
        )
        .unwrap();
        let now = NaiveDate::from_ymd_opt(2026, 12, 7)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();

        let proposal = scheduler.propose_schedule(&[task], &[], &[], now);
        // 4 days inclusive (Dec 7..=Dec 10) -> max 1h/day across 4 days
        assert_eq!(proposal.slots.len(), 4);
        for (idx, slot) in proposal.slots.iter().enumerate() {
            assert_eq!((slot.end_time - slot.start_time).num_minutes(), 60);
            assert_eq!(
                slot.start_time.date(),
                NaiveDate::from_ymd_opt(2026, 12, 7 + idx as u32).unwrap()
            );
        }
    }
}
