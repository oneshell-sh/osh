//! Real-runtime trace conformance for `docs/tla/JitCodeArenaLifecycle.tla`.
//!
//! Attaches an `ArenaObserver` to a real `ForgeJitBackend` inside `ShellVm`, sets a tight
//! 2-chunk budget (`MaxChunks = 2`, `ChunkSize = 2`, `MaxBudget = 4`), drives real Zsh
//! function compilation, execution, active-chunk flush, and budget-triggered reclamation,
//! and verifies the projected trace against `docs/tla/JitCodeArenaLifecycle.tla` via
//! `everystate conform`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, SourceId};
use osh_jit::{ArenaTraceEvent, ForgeJitBackend};
use osh_parse::SyntaxView;
use osh_parse::zsh::{RUNTIME_PARSER, parse_zsh_all};
use osh_state::ShellState;
use osh_sys::MockWorld;
use osh_vm::{NoopEvalHost, ShellVm};

const MAX_CHUNKS: usize = 2;
const CHUNK_SIZE_UNITS: usize = 2;

#[derive(Clone, Debug)]
struct ProjectedModel {
    state: [&'static str; MAX_CHUNKS],
    stub_page_writable: [bool; MAX_CHUNKS],
    stub_sealed: [bool; MAX_CHUNKS],
    tail_page_writable: [bool; MAX_CHUNKS],
    executable: [bool; MAX_CHUNKS],
    active_frames: [usize; MAX_CHUNKS],
    used_slots: [usize; MAX_CHUNKS],
    has_ref: [bool; MAX_CHUNKS],
    mapped_bytes: usize,
    id_to_slot: BTreeMap<u32, usize>,
}

impl ProjectedModel {
    fn new() -> Self {
        Self {
            state: ["Unallocated"; MAX_CHUNKS],
            stub_page_writable: [false; MAX_CHUNKS],
            stub_sealed: [false; MAX_CHUNKS],
            tail_page_writable: [false; MAX_CHUNKS],
            executable: [false; MAX_CHUNKS],
            active_frames: [0; MAX_CHUNKS],
            used_slots: [0; MAX_CHUNKS],
            has_ref: [false; MAX_CHUNKS],
            mapped_bytes: 0,
            id_to_slot: BTreeMap::new(),
        }
    }

    fn alloc_slot(&mut self, chunk_id: u32) -> usize {
        if let Some(&slot) = self.id_to_slot.get(&chunk_id) {
            return slot;
        }
        let slot = (0..MAX_CHUNKS)
            .find(|&idx| matches!(self.state[idx], "Unallocated" | "Unmapped"))
            .expect("free TLA+ chunk slot within MaxChunks = 2");
        self.id_to_slot.insert(chunk_id, slot);
        slot
    }

    fn slot_of(&self, chunk_id: u32) -> usize {
        *self
            .id_to_slot
            .get(&chunk_id)
            .expect("event chunk_id must have been allocated")
    }

    fn state_json(&self) -> String {
        format!(
            r#"{{"state":["{}","{}"],"stubPageWritable":[{},{}],"stubSealed":[{},{}],"tailPageWritable":[{},{}],"executable":[{},{}],"activeFrames":[{},{}],"usedSlots":[{},{}],"hasRef":[{},{}],"mappedBytes":{}}}"#,
            self.state[0],
            self.state[1],
            self.stub_page_writable[0],
            self.stub_page_writable[1],
            self.stub_sealed[0],
            self.stub_sealed[1],
            self.tail_page_writable[0],
            self.tail_page_writable[1],
            self.executable[0],
            self.executable[1],
            self.active_frames[0],
            self.active_frames[1],
            self.used_slots[0],
            self.used_slots[1],
            self.has_ref[0],
            self.has_ref[1],
            self.mapped_bytes,
        )
    }

    fn apply_event(&mut self, ev: ArenaTraceEvent) -> String {
        let (action, slot) = match ev {
            ArenaTraceEvent::AllocChunk { chunk_id, .. } => {
                let s = self.alloc_slot(chunk_id);
                self.state[s] = "InitStubRW";
                self.stub_page_writable[s] = true;
                self.stub_sealed[s] = false;
                self.tail_page_writable[s] = false;
                self.executable[s] = false;
                self.used_slots[s] = 0;
                self.has_ref[s] = true;
                self.mapped_bytes += CHUNK_SIZE_UNITS;
                ("AllocChunk", s)
            }
            ArenaTraceEvent::SealStubPage { chunk_id } => {
                let s = self.slot_of(chunk_id);
                self.state[s] = "SealedRX";
                self.stub_page_writable[s] = false;
                self.stub_sealed[s] = true;
                self.executable[s] = true;
                ("SealStubPage", s)
            }
            ArenaTraceEvent::BeginPatchTail { chunk_id } => {
                let s = self.slot_of(chunk_id);
                self.state[s] = "PatchingTailRW";
                self.tail_page_writable[s] = true;
                self.executable[s] = false;
                ("BeginPatchTail", s)
            }
            ArenaTraceEvent::FinishPatchTail { chunk_id } => {
                let s = self.slot_of(chunk_id);
                self.state[s] = "SealedRX";
                self.tail_page_writable[s] = false;
                self.executable[s] = true;
                self.used_slots[s] += 1;
                ("FinishPatchTail", s)
            }
            ArenaTraceEvent::EnterFrame { chunk_id } => {
                let s = self.slot_of(chunk_id);
                self.active_frames[s] += 1;
                ("EnterFrame", s)
            }
            ArenaTraceEvent::ExitFrame { chunk_id } => {
                let s = self.slot_of(chunk_id);
                self.active_frames[s] -= 1;
                ("ExitFrame", s)
            }
            ArenaTraceEvent::BeginFlush { chunk_id } => {
                let s = self.slot_of(chunk_id);
                self.state[s] = "Flushing";
                self.has_ref[s] = false;
                ("BeginFlush", s)
            }
            ArenaTraceEvent::UnmapChunk { chunk_id, .. } => {
                let s = self.slot_of(chunk_id);
                self.state[s] = "Unmapped";
                self.executable[s] = false;
                self.tail_page_writable[s] = false;
                self.stub_page_writable[s] = false;
                self.stub_sealed[s] = false;
                self.used_slots[s] = 0;
                self.mapped_bytes -= CHUNK_SIZE_UNITS;
                self.id_to_slot.remove(&chunk_id);
                ("UnmapChunk", s)
            }
        };
        format!(
            r#"{{"action":"{action}","params":[{}],"state":{}}}"#,
            slot + 1,
            self.state_json()
        )
    }
}

fn eval_script(vm: &mut ShellVm, state: &mut ShellState, script: &str) -> (ExitStatus, Vec<u8>) {
    let mut world = MockWorld::new();
    let mut builtins = BuiltinRegistry::new();
    let mut host = NoopEvalHost;
    let syntax = state.syntax_view();
    let view = SyntaxView::with_options(&syntax);
    let units = parse_zsh_all(
        script.as_bytes(),
        SourceId(0),
        &view,
        Arc::make_mut(&mut state.core.interner),
    )
    .expect("valid Zsh script");
    let mut status = ExitStatus::SUCCESS;
    for unit in &units {
        status = vm
            .exec_hir(state, &mut world, &mut builtins, &mut host, unit)
            .expect("exec_hir succeeds");
    }
    (status, world.stdout_bytes().to_vec())
}

#[test]
fn real_jit_code_arena_lifecycle_trace_conforms_to_tla_spec() {
    let events: Arc<Mutex<Vec<ArenaTraceEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let mut backend = ForgeJitBackend::new_with_runtime().expect("host ISA");
    let obs_events = Arc::clone(&events);
    backend.set_arena_observer(Some(Arc::new(move |ev| {
        obs_events.lock().expect("trace lock").push(ev);
    })));
    // Allow 2 chunks simultaneously (matches `MaxChunks = 2, ChunkSize = 2, MaxBudget = 4`).
    let chunk_size = 64 * 1024;
    backend.set_code_budget_bytes(chunk_size * MAX_CHUNKS);

    let mut vm = ShellVm::new(Some(backend));
    vm.set_runtime_parser(|_| RUNTIME_PARSER);
    let mut state = ShellState::new(DialectId::Zsh, false);

    // Compile and run 2 hot functions into chunk 1 (`usedSlots` reaches `ChunkSize = 2`).
    let (st, out) = eval_script(
        &mut vm,
        &mut state,
        r#"
integer acc=0
f1() { (( acc += 1 )); }
f2() { (( acc += 2 )); }
integer k=0
while (( k < 18 )); do
  (( k += 1 ))
  fn=f1; $fn
  fn=f2; $fn
done
print -r -- "$acc"
"#,
    );
    assert_eq!(st, ExitStatus::SUCCESS);
    assert_eq!(out, b"54\n");

    // Flush active chunk and drop live references by redefining f1/f2 so chunk 1 unmaps cleanly.
    vm.flush_jit_code_cache();
    assert_eq!(vm.jit_mapped_bytes(), 0);

    // Recompile f1 into a fresh chunk slot to exercise reuse after UnmapChunk.
    let (st2, out2) = eval_script(
        &mut vm,
        &mut state,
        r#"
integer k=0
while (( k < 18 )); do
  (( k += 1 ))
  fn=f1; $fn
done
print -r -- "$acc"
"#,
    );
    assert_eq!(st2, ExitStatus::SUCCESS);
    assert_eq!(out2, b"72\n");
    vm.flush_jit_code_cache();
    assert_eq!(vm.jit_mapped_bytes(), 0);

    let recorded = events.lock().expect("trace lock").clone();
    assert!(
        recorded
            .iter()
            .any(|e| matches!(e, ArenaTraceEvent::AllocChunk { .. }))
    );
    assert!(
        recorded
            .iter()
            .any(|e| matches!(e, ArenaTraceEvent::SealStubPage { .. }))
    );
    assert!(
        recorded
            .iter()
            .any(|e| matches!(e, ArenaTraceEvent::BeginPatchTail { .. }))
    );
    assert!(
        recorded
            .iter()
            .any(|e| matches!(e, ArenaTraceEvent::FinishPatchTail { .. }))
    );
    assert!(
        recorded
            .iter()
            .any(|e| matches!(e, ArenaTraceEvent::EnterFrame { .. }))
    );
    assert!(
        recorded
            .iter()
            .any(|e| matches!(e, ArenaTraceEvent::ExitFrame { .. }))
    );
    assert!(
        recorded
            .iter()
            .any(|e| matches!(e, ArenaTraceEvent::BeginFlush { .. }))
    );
    assert!(
        recorded
            .iter()
            .any(|e| matches!(e, ArenaTraceEvent::UnmapChunk { .. }))
    );

    let mut model = ProjectedModel::new();
    let mut trace_lines = vec![format!(r#"{{"state":{}}}"#, model.state_json())];
    let mut first_patch_idx = None;
    let mut first_unmap_idx = None;
    for (idx, &ev) in recorded.iter().enumerate() {
        let line = model.apply_event(ev);
        if first_patch_idx.is_none() && matches!(ev, ArenaTraceEvent::BeginPatchTail { .. }) {
            first_patch_idx = Some(idx + 1);
        }
        if first_unmap_idx.is_none() && matches!(ev, ArenaTraceEvent::UnmapChunk { .. }) {
            first_unmap_idx = Some(idx + 1);
        }
        trace_lines.push(line);
    }

    let refs: Vec<&str> = trace_lines.iter().map(String::as_str).collect();
    // Negative-control 1: StrictWX violation (tailPageWritable=true while executable=true).
    let wx_bad = [
        r#"{"action":"BeginPatchTail","params":[1],"state":{"state":["PatchingTailRW","Unallocated"],"stubPageWritable":[false,false],"stubSealed":[true,false],"tailPageWritable":[true,false],"executable":[true,false],"activeFrames":[0,0],"usedSlots":[0,0],"hasRef":[true,false],"mappedBytes":2}}"#,
    ];
    super::check_spec(
        "JitCodeArenaLifecycle",
        &refs,
        first_patch_idx.expect("BeginPatchTail"),
        &wx_bad,
    );

    // Negative-control 2: NoUnmapWhileActive violation (Unmapped with activeFrames=1).
    let unmap_bad = [
        r#"{"action":"UnmapChunk","params":[1],"state":{"state":["Unmapped","Unallocated"],"stubPageWritable":[false,false],"stubSealed":[false,false],"tailPageWritable":[false,false],"executable":[false,false],"activeFrames":[1,0],"usedSlots":[0,0],"hasRef":[false,false],"mappedBytes":0}}"#,
    ];
    super::check_spec(
        "JitCodeArenaLifecycle",
        &refs,
        first_unmap_idx.expect("UnmapChunk"),
        &unmap_bad,
    );
}
