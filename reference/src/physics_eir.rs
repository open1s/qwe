//! EIR-backed physics: lower a physics system to an `EirModule` and execute it
//! through the EIR interpreter against a `Scene`.
//!
//! This is the "do not bypass EIR" path: high-level component behavior is
//! expressed as a typed Domain/EIR program, not as ad-hoc host code. The
//! interpreter produces ordered `WorldWrite`s that are applied back to the
//! scene (RFC-0023 transaction effect).

use crate::components::{Transform, Velocity};
use crate::eir::{ComponentRef, EirModule, EirRuntime, Function, Instruction, Opcode, ValueType};
use crate::math::Vec3;
use crate::scene::Scene;
use crate::schema::ComponentIdentity;
use pwe_api::{ComponentTypeId, Hash256, Result};

/// RFC-0019 canonical `ComponentTypeId` for a component whose semantic identity
/// is `namespace.stable_name` at the given major version. This is the same value
/// a WIR `Schema` derives from its `ComponentIdentity`, so the WIR data plane and
/// the EIR runtime address components with one shared ID space.
///
/// Names are fixed, lowercase, and versioned here, so `type_id()` cannot fail.
fn canonical_component_id(namespace: &str, stable_name: &str, major: u32) -> ComponentTypeId {
    let build = || ComponentIdentity {
        namespace: namespace.into(),
        stable_name: stable_name.into(),
        major_version: major,
    };
    // Names are lowercase by construction; if an unexpected name is ever derived,
    // fall back to its lowercase form rather than panicking in a runtime path.
    build()
        .type_id()
        .or_else(|_| {
            ComponentIdentity {
                namespace: namespace.into(),
                stable_name: stable_name.to_lowercase(),
                major_version: major,
            }
            .type_id()
        })
        .unwrap_or_else(|_| {
            ComponentIdentity {
                namespace: "pwe.lang".into(),
                stable_name: "invalid_component".into(),
                major_version: 1,
            }
            .type_id()
            .expect("fixed valid component identity")
        })
}

// The fixed component ids are pure functions of constant strings, but deriving
// one runs SHA-256. They are read on every field/view access, so memoize them:
// a single `OnceLock` per id turns a per-read hash into one atomic load.
fn fixed_id(
    slot: &'static std::sync::OnceLock<ComponentTypeId>,
    namespace: &str,
    name: &str,
) -> ComponentTypeId {
    *slot.get_or_init(|| canonical_component_id(namespace, name, 1))
}

/// Canonical id of the `Transform` component (`pwe.physics.transform` v1).
pub fn transform_id() -> ComponentTypeId {
    static ID: std::sync::OnceLock<ComponentTypeId> = std::sync::OnceLock::new();
    fixed_id(&ID, "pwe.physics", "transform")
}
/// Canonical id of the `Velocity` component (`pwe.physics.velocity` v1).
pub fn velocity_id() -> ComponentTypeId {
    static ID: std::sync::OnceLock<ComponentTypeId> = std::sync::OnceLock::new();
    fixed_id(&ID, "pwe.physics", "velocity")
}
/// Canonical id of the `RigidBody` component (`pwe.physics.rigid_body` v1).
pub fn rigid_body_id() -> ComponentTypeId {
    static ID: std::sync::OnceLock<ComponentTypeId> = std::sync::OnceLock::new();
    fixed_id(&ID, "pwe.physics", "rigid_body")
}
/// Canonical id of the `State` component (`pwe.physics.state` v1).
pub fn state_id() -> ComponentTypeId {
    static ID: std::sync::OnceLock<ComponentTypeId> = std::sync::OnceLock::new();
    fixed_id(&ID, "pwe.physics", "state")
}
/// Canonical id of the global simulation clock (`pwe.time.clock` v1).
pub fn sim_time_id() -> ComponentTypeId {
    static ID: std::sync::OnceLock<ComponentTypeId> = std::sync::OnceLock::new();
    fixed_id(&ID, "pwe.time", "clock")
}

/// RFC-0049: canonical id of the current step's **time scale**
/// (`pwe.time.scale` v1) — the step-start snapshot read by the language
/// `time_scale()` builtin and by the scaled `dt` local. Like the clock it does
/// not belong to an entity; the `SceneRuntime` serves it.
pub fn time_scale_id() -> ComponentTypeId {
    static ID: std::sync::OnceLock<ComponentTypeId> = std::sync::OnceLock::new();
    fixed_id(&ID, "pwe.time", "scale")
}

/// RFC-0049: canonical id of the current step's **effective length** in
/// simulation seconds (`pwe.time.step_dt` v1), read by the language `step_dt()`
/// builtin. Served by the `SceneRuntime` alongside the clock.
pub fn step_dt_id() -> ComponentTypeId {
    static ID: std::sync::OnceLock<ComponentTypeId> = std::sync::OnceLock::new();
    fixed_id(&ID, "pwe.time", "step_dt")
}

/// RFC-0049: lower a baked `dt` constant to the **effective** step
/// `base * time_scale()` rather than the declared one. The scale is read
/// through the `pwe.time.scale` world pseudo-component (`ReadView`), so the
/// instruction stays eligible for the native JIT and the threaded dispatcher;
/// at the default scale `1.0` the multiply is exact, so an unscaled run is
/// bit-identical to one that baked the constant.
///
/// Any integrator coefficient derived from `dt` — substep shifts, combine
/// weights, Courant numbers, damping decay — must go through this. Baking them
/// while scaling only the clock makes a scaled run advance `t` with the state
/// standing still. Returns the scaled register.
pub(crate) fn scaled_dt_reg(
    base: u32,
    next_id: &mut u32,
    out: &mut Vec<crate::eir::Instruction>,
) -> u32 {
    let scale = *next_id;
    *next_id += 1;
    out.push(instr(
        Opcode::ReadView,
        scale,
        Some(ValueType::F64),
        vec![],
        None,
        Some(cr(0, time_scale_id(), 0)),
    ));
    let scaled = *next_id;
    *next_id += 1;
    out.push(instr(
        Opcode::Mul,
        scaled,
        Some(ValueType::F64),
        vec![base, scale],
        None,
        None,
    ));
    scaled
}

/// RFC-0038: canonical `ComponentTypeId` of the per-entity `active` flag.
pub fn active_id() -> ComponentTypeId {
    static ID: std::sync::OnceLock<ComponentTypeId> = std::sync::OnceLock::new();
    fixed_id(&ID, "pwe.lang", "active")
}

/// Canonical `ComponentTypeId` for the hidden per-entity invariant verdict
/// component: each `invariant` system writes its 0/1 check result here so the
/// host can fail the step when an invariant is violated.
pub fn conserved_id() -> ComponentTypeId {
    static ID: std::sync::OnceLock<ComponentTypeId> = std::sync::OnceLock::new();
    fixed_id(&ID, "pwe.lang", "conserved")
}

pub fn check_id() -> ComponentTypeId {
    static ID: std::sync::OnceLock<ComponentTypeId> = std::sync::OnceLock::new();
    fixed_id(&ID, "pwe.lang", "check")
}

/// Canonical `ComponentTypeId` for the hidden per-entity `gillespie` budget
/// verdict component: each `gillespie` system writes 1 here when the step
/// needed more reactions than its `events` budget allowed, so the host can fail
/// the step instead of silently truncating the trajectory.
pub fn gillespie_budget_id() -> ComponentTypeId {
    static ID: std::sync::OnceLock<ComponentTypeId> = std::sync::OnceLock::new();
    fixed_id(&ID, "pwe.lang", "gillespie_budget")
}

/// Canonical `ComponentTypeId` for a named model parameter
/// (`pwe.lang.param.<name>`); rules read parameters through `read_field`.
///
/// Parameters are a language-owned addressing scheme, not WIR schema
/// components, so the id is derived directly (domain-separated SHA-256 of the
/// raw name) rather than through `ComponentIdentity` — parameter names may be
/// uppercase or otherwise outside the schema's lowercase name grammar.
pub fn param_component_id(name: &str) -> ComponentTypeId {
    let mut input = b"pwe.lang.param/v1\0".to_vec();
    input.extend_from_slice(name.as_bytes());
    let h = crate::sha256::digest(&input);
    ComponentTypeId(h.0[..16].try_into().expect("length-checked slice"))
}

/// Canonical `ComponentTypeId` for a named grid field (`pwe.lang.field.<name>`);
/// the EIR runtime addresses field cells with this component id, and the
/// field's width rides in the ComponentRef's offset.
pub fn field_component_id(name: &str) -> ComponentTypeId {
    canonical_component_id("pwe.lang", &format!("field.{name}"), 1)
}

/// Field offsets (bytes) within the canonical component encodings.
pub mod field {
    pub const POS_X: u32 = 0; // Transform.position.x
    pub const POS_Y: u32 = 8; // Transform.position.y
    pub const POS_Z: u32 = 16; // Transform.position.z
    pub const VEL_X: u32 = 0; // Velocity.linear.x
    pub const VEL_Y: u32 = 8; // Velocity.linear.y
    pub const VEL_Z: u32 = 16; // Velocity.linear.z
    /// RigidBody.mass (f64).
    pub const MASS: u32 = 0;
    /// RigidBody.is_dynamic (u8).
    pub const IS_DYNAMIC: u32 = 24;
    /// Byte offset of the simulation-clock field (a single f64 seconds value).
    pub const SIM_TIME: u32 = 0;
    /// Byte offset of state slot `i` in the generic `State` component.
    pub fn state_slot(i: usize) -> u32 {
        (i as u32) * crate::components::State::SLOT_BYTES as u32
    }
    pub const STATE_SLOT_BYTES: u32 = 8;
}

/// The canonical component ids used on the hot read/write path, resolved once
/// per runtime instead of re-reading a `OnceLock` on every field access.
#[derive(Clone, Copy)]
struct CanonicalIds {
    transform: ComponentTypeId,
    velocity: ComponentTypeId,
    rigid_body: ComponentTypeId,
    state: ComponentTypeId,
    active: ComponentTypeId,
    sim_time: ComponentTypeId,
    time_scale: ComponentTypeId,
    step_dt: ComponentTypeId,
}

impl CanonicalIds {
    fn resolve() -> Self {
        Self {
            transform: transform_id(),
            velocity: velocity_id(),
            rigid_body: rigid_body_id(),
            state: state_id(),
            active: active_id(),
            sim_time: sim_time_id(),
            time_scale: time_scale_id(),
            step_dt: step_dt_id(),
        }
    }
}

/// A fast, non-cryptographic hasher for the runtime's hot key maps.
///
/// `read_committed_field` hashes the 36-byte `(entity, component, offset)` read
/// key on every cross-body field read — tens of thousands of times per nbody
/// step — and the standard library's SipHash costs more than the rest of the
/// lookup put together. This is the multiply-rotate scheme (`FxHash`): one
/// rotate, one xor and one multiply per 8-byte word.
///
/// It is not collision-resistant against adversarial keys. That is acceptable
/// here and only here: these maps are keyed by component ids and byte offsets
/// the compiled program itself produced, never by remote input, and nothing
/// iterates them in an order that reaches program output (only `get`, `insert`,
/// `extend`, `take` and `is_empty` are used), so the map's bucket order cannot
/// change a simulation result.
#[derive(Default, Clone, Copy)]
struct FxHasher {
    hash: u64,
}

/// Odd multiplier with good bit diffusion (the `FxHash`/`rustc-hash` constant).
const FX_MULT: u64 = 0x517c_c1b7_2722_0a95;

impl FxHasher {
    #[inline]
    fn word(&mut self, w: u64) {
        self.hash = (self.hash.rotate_left(5) ^ w).wrapping_mul(FX_MULT);
    }
}

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        // Each field of the key tuple is written separately, so the common case
        // is a short slice; handle the 8-byte words then the tail.
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            self.word(u64::from_le_bytes(c.try_into().expect("8-byte chunk")));
        }
        let rest = chunks.remainder();
        if !rest.is_empty() {
            let mut buf = [0u8; 8];
            buf[..rest.len()].copy_from_slice(rest);
            self.word(u64::from_le_bytes(buf));
        }
    }
    #[inline]
    fn write_u128(&mut self, v: u128) {
        self.word(v as u64);
        self.word((v >> 64) as u64);
    }
    #[inline]
    fn write_u32(&mut self, v: u32) {
        self.word(u64::from(v));
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

/// `BuildHasher` for [`FxHasher`]: a fixed seed, so a map's layout depends only
/// on its keys (reproducible across runs and processes).
#[derive(Default, Clone, Copy)]
struct FxBuildHasher;

impl std::hash::BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;
    #[inline]
    fn build_hasher(&self) -> FxHasher {
        FxHasher::default()
    }
}

/// The read/write overlay key: entity id, component id, byte offset.
type FieldKey = (u128, ComponentTypeId, u32);

/// A `HashMap` keyed by [`FieldKey`] with the fast hasher.
type FieldMap = std::collections::HashMap<FieldKey, u64, FxBuildHasher>;

/// What `read_field_impl`'s component-classification prefix resolved a
/// component id to.
///
/// Every arm is a function of the component id alone — the runtime's
/// `param_ids`/`field_ids` maps and its canonical ids are fixed at
/// construction and never mutated — so a classification is stable for the
/// runtime's whole lifetime and safe to memoize. Deliberately payload-free and
/// one byte wide: it is read and written through a `Cell` on every field read,
/// so its size is part of the hot path. `Param`/`Field` re-probe their map on
/// a hit; those are the rare arms.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum ComponentClass {
    SimTime,
    TimeScale,
    StepDt,
    Param,
    Field,
    Transform,
    Velocity,
    RigidBody,
    State,
    Active,
    /// None of the above: an unresolved reference.
    Unresolved,
}

/// A runtime adapter that reads component fields from a `Scene`, applying
/// in-interpretation writes via an overlay so later reads observe them.
pub struct SceneRuntime<'a> {
    pub scene: &'a Scene,
    pending: FieldMap,
    /// Writes committed at the last system barrier. Committed reads use this
    /// (plus the scene), so every entity of a system sees one start-of-system
    /// snapshot while later systems see earlier systems' writes.
    committed: FieldMap,
    /// Distinct component ids present in `committed`, sorted.
    ///
    /// The component is part of the map key, so a read whose component is
    /// absent cannot hit and can skip the hash-and-probe entirely. On the
    /// nbody kernel every cross-body read is a `state` slot while `committed`
    /// holds only the previous step's `velocity` writes, so this removes tens
    /// of thousands of pointless probes per step. Recomputed in
    /// `commit_barrier`, the only place `committed` grows.
    committed_components: Vec<ComponentTypeId>,
    /// A **dense** per-field overlay of cell values written so far this step,
    /// materialized lazily from the `Field` on the first grid write. Grid
    /// read-after-write therefore costs O(1), not a tree lookup per cell
    /// (RFC-0037). Materialized only when a grid cell is written.
    field_overlay: std::collections::BTreeMap<ComponentTypeId, Vec<f64>>,
    /// Canonical field component id -> the scene's grid field, for
    /// `ReadFieldCell`/`FieldLaplacian` cell access.
    field_ids: std::collections::BTreeMap<ComponentTypeId, &'a crate::field::Field>,
    /// Canonical parameter component id -> the parameter value.
    param_ids: std::collections::BTreeMap<ComponentTypeId, f64>,
    /// Canonical component ids, resolved once (hot-path fast access).
    ids: CanonicalIds,
    /// One-entry memo for `classify`, split into an id and a tag so a hit costs
    /// one 16-byte compare and one byte load.
    ///
    /// A step issues tens of thousands of field reads across a handful of
    /// component types (nbody: 33k reads over ~7), so the classification prefix
    /// — three canonical-id compares plus the `param_ids`/`field_ids` probes —
    /// is almost entirely repetition. Seeded with a correct entry (`sim_time`)
    /// rather than a sentinel, so there is no "empty" state to test.
    class_id: std::cell::Cell<ComponentTypeId>,
    class_tag: std::cell::Cell<ComponentClass>,
    /// Entity ids in ascending order, parallel to `entity_refs`.
    ///
    /// Every entity-scoped field read resolves its body through this instead of
    /// `Scene::entities`. That `BTreeMap` stores whole `Entity` values inline,
    /// so a node spans hundreds of bytes and each level is its own cache line;
    /// a binary search over a packed `u128` key array stays inside a couple of
    /// lines. Measured on the nbody kernel: ~9 ns -> ~2 ns per lookup, about a
    /// fifth of a step. `BTreeMap` iteration is already ordered by `EntityId`,
    /// so collecting it yields the sorted arrays directly.
    entity_ids: Vec<u128>,
    entity_refs: Vec<&'a crate::scene::Entity>,
    /// RFC-0049: the step-start time scale and effective step length, served to
    /// the EIR as the `pwe.time.scale` / `pwe.time.step_dt` pseudo-components.
    /// They are fixed for the whole step (a `set_time_scale` applies next step),
    /// so every system of a step integrates with one scale.
    time_scale: f64,
    step_dt: f64,
    /// Optional Metal GPU context for field sweeps (`pwe run --gpu`).
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    gpu: Option<&'a crate::gpu::Gpu>,
}

impl<'a> SceneRuntime<'a> {
    pub fn new(scene: &'a Scene) -> Self {
        let mut field_ids = std::collections::BTreeMap::new();
        for (name, f) in &scene.fields {
            field_ids.insert(field_component_id(name), f);
        }
        let mut param_ids = std::collections::BTreeMap::new();
        for (name, v) in &scene.params {
            param_ids.insert(param_component_id(name), *v);
        }
        let mut entity_ids: Vec<u128> = Vec::with_capacity(scene.entities.len());
        let mut entity_refs: Vec<&crate::scene::Entity> = Vec::with_capacity(scene.entities.len());
        for (id, e) in &scene.entities {
            entity_ids.push(id.0);
            entity_refs.push(e);
        }
        Self {
            scene,
            pending: FieldMap::default(),
            committed: FieldMap::default(),
            committed_components: Vec::new(),
            field_overlay: std::collections::BTreeMap::new(),
            field_ids,
            param_ids,
            ids: CanonicalIds::resolve(),
            class_id: std::cell::Cell::new(sim_time_id()),
            class_tag: std::cell::Cell::new(ComponentClass::SimTime),
            entity_ids,
            entity_refs,
            time_scale: 1.0,
            step_dt: 0.0,
            #[cfg(all(feature = "gpu", target_os = "macos"))]
            gpu: None,
        }
    }

    /// Resolves an entity id to its body through the packed index.
    #[inline]
    fn entity(&self, id: u128) -> Option<&'a crate::scene::Entity> {
        match self.entity_ids.binary_search(&id) {
            Ok(i) => Some(self.entity_refs[i]),
            Err(_) => None,
        }
    }

    /// RFC-0049: publishes the step's time scale and effective step length to
    /// the EIR (`time_scale()` / `step_dt()` / the scaled `dt` local read them).
    /// Called once per step with the values captured at step entry, so every
    /// system in the step sees one consistent scale.
    pub fn set_time_context(&mut self, time_scale: f64, step_dt: f64) {
        self.time_scale = time_scale;
        self.step_dt = step_dt;
    }

    /// Attaches an optional Metal GPU context (field sweeps run on the GPU when
    /// present). Only built with `--features gpu` on macOS.
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    pub fn with_gpu(scene: &'a Scene, gpu: Option<&'a crate::gpu::Gpu>) -> Self {
        let mut rt = Self::new(scene);
        rt.gpu = gpu;
        rt
    }
}

impl<'a> SceneRuntime<'a> {
    /// A stale-handle error for a missing entity component.
    ///
    /// Outlined and cold on purpose: building the 16-byte `Error` inline in
    /// each arm of the read path bloats the frame of a function the
    /// interpreter calls tens of thousands of times per step, and that frame is
    /// what the call actually costs.
    #[cold]
    #[inline(never)]
    fn stale_component(detail: u32) -> pwe_api::Error {
        pwe_api::Error {
            status: pwe_api::Status::HandleStale,
            detail,
            byte_offset: 0,
        }
    }

    /// Classifies a component id against the runtime's fixed tables, memoizing
    /// the answer in `class_id`/`class_tag`.
    #[inline]
    fn classify(&self, component: ComponentTypeId) -> ComponentClass {
        if self.class_id.get() == component {
            return self.class_tag.get();
        }
        let tag = self.classify_uncached(component);
        self.class_id.set(component);
        self.class_tag.set(tag);
        tag
    }

    /// The uncached classification. Probe order is the historical one and is
    /// load-bearing: a component that is both a registered parameter and a
    /// canonical entity component must resolve as the parameter.
    fn classify_uncached(&self, component: ComponentTypeId) -> ComponentClass {
        if component == self.ids.sim_time {
            ComponentClass::SimTime
        } else if component == self.ids.time_scale {
            ComponentClass::TimeScale
        } else if component == self.ids.step_dt {
            ComponentClass::StepDt
        } else if self.param_ids.contains_key(&component) {
            ComponentClass::Param
        } else if self.field_ids.contains_key(&component) {
            ComponentClass::Field
        } else if component == self.ids.transform {
            ComponentClass::Transform
        } else if component == self.ids.velocity {
            ComponentClass::Velocity
        } else if component == self.ids.rigid_body {
            ComponentClass::RigidBody
        } else if component == self.ids.state {
            ComponentClass::State
        } else if component == self.ids.active {
            ComponentClass::Active
        } else {
            ComponentClass::Unresolved
        }
    }

    /// Extracts an entity-scoped component's value, or `None` when the
    /// component is absent from the entity.
    ///
    /// Shared by the call-free hot path of `read_field_impl` (where `None`
    /// means "fall through to the cold half") and by that cold half (where it
    /// becomes the stale-handle error). A body without an explicit `state`
    /// reads as all-zeros rather than erroring, so `State` never yields `None`.
    #[inline]
    fn entity_component(
        e: &crate::scene::Entity,
        target: ComponentRef,
        class: ComponentClass,
    ) -> Option<u64> {
        match class {
            ComponentClass::Transform => e.transform.map(|t| match target.offset {
                field::POS_X => t.position.x.to_bits(),
                field::POS_Y => t.position.y.to_bits(),
                field::POS_Z => t.position.z.to_bits(),
                _ => 0,
            }),
            ComponentClass::Velocity => e.velocity.map(|v| match target.offset {
                field::VEL_X => v.linear.x.to_bits(),
                field::VEL_Y => v.linear.y.to_bits(),
                field::VEL_Z => v.linear.z.to_bits(),
                _ => 0,
            }),
            ComponentClass::RigidBody => e.rigid_body.map(|rb| match target.offset {
                field::MASS => rb.mass.to_bits(),
                field::IS_DYNAMIC => rb.is_dynamic as u64,
                _ => 0,
            }),
            ComponentClass::State => {
                let slot = (target.offset / field::STATE_SLOT_BYTES) as usize;
                Some(
                    e.state
                        .as_ref()
                        .and_then(|st| st.values.get(slot).copied())
                        .map(f64::to_bits)
                        .unwrap_or(0),
                )
            }
            ComponentClass::Active => Some(e.active as u64),
            _ => None,
        }
    }

    /// The stale-handle detail code for an absent entity component.
    #[inline]
    fn stale_detail(class: ComponentClass) -> u32 {
        match class {
            ComponentClass::Transform => 2,
            ComponentClass::Velocity => 3,
            ComponentClass::RigidBody => 4,
            _ => 1,
        }
    }

    /// Shared read logic; `use_pending` selects whether in-interpretation writes
    /// (the overlay) are honored. Cross-body reads (`nbody`, `@name`) use the
    /// committed snapshot so every body sees the same start-of-step state,
    /// preserving Newton's third law.
    ///
    /// The common shape — a cached classification plus an entity-scoped read —
    /// is deliberately call-free. The interpreter invokes this tens of
    /// thousands of times per step through a vtable, and a callee that calls
    /// anything needs callee-saved registers, whose save/restore is a serial
    /// chain on the critical path of every read. Anything else drops to
    /// `read_field_cold`.
    #[inline]
    fn read_field_impl(&self, target: ComponentRef, use_pending: bool) -> Result<u64> {
        if use_pending && !self.pending.is_empty() {
            if let Some(&v) = self
                .pending
                .get(&(target.entity, target.component, target.offset))
            {
                return Ok(v);
            }
        }
        if !self.committed.is_empty()
            && self
                .committed_components
                .binary_search(&target.component)
                .is_ok()
        {
            if let Some(&v) = self
                .committed
                .get(&(target.entity, target.component, target.offset))
            {
                return Ok(v);
            }
        }
        if self.class_id.get() == target.component {
            let class = self.class_tag.get();
            if target.entity != 0
                && matches!(
                    class,
                    ComponentClass::Transform
                        | ComponentClass::Velocity
                        | ComponentClass::RigidBody
                        | ComponentClass::State
                        | ComponentClass::Active
                )
            {
                if let Some(e) = self.entity(target.entity) {
                    if let Some(v) = Self::entity_component(e, target, class) {
                        return Ok(v);
                    }
                }
            }
        }
        self.read_field_cold(target, use_pending)
    }

    /// Everything `read_field_impl`'s call-free fast path does not cover: an
    /// uncached classification, the world-level scalars, registered parameters,
    /// grid cells, unresolved references, and the stale-handle errors.
    #[inline(never)]
    fn read_field_cold(&self, target: ComponentRef, _use_pending: bool) -> Result<u64> {
        // One classification serves both halves of the read: the world-level
        // arms (clock, time scale, parameters, grid fields) never reach the
        // entity lookup, and the entity-scoped arms never reach them.
        let class = self.classify(target.component);
        if matches!(
            class,
            ComponentClass::Transform
                | ComponentClass::Velocity
                | ComponentClass::RigidBody
                | ComponentClass::State
                | ComponentClass::Active
        ) {
            if target.entity == 0 {
                // A world-level component that is not a registered parameter,
                // clock, or field: an unresolved reference (a bare name bound to
                // a not-registered parameter component, or a bare `dt`/typo).
                // These read 0.0 — the documented unresolved-reference
                // convention. Entity ids are 1-based, so entity 0 is never a
                // real body.
                return Ok(0.0f64.to_bits());
            }
            let e = self
                .entity(target.entity)
                .ok_or_else(|| Self::stale_component(1))?;
            return Self::entity_component(e, target, class)
                .ok_or_else(|| Self::stale_component(Self::stale_detail(class)));
        }
        // The global simulation clock (`t`) does not belong to any entity.
        if class == ComponentClass::SimTime {
            return Ok(self.scene.sim_time.to_bits());
        }
        // RFC-0049: the step's time scale and effective step length are served
        // like the clock — world-level scalars, not entity fields.
        if class == ComponentClass::TimeScale {
            return Ok(self.time_scale.to_bits());
        }
        if class == ComponentClass::StepDt {
            return Ok(self.step_dt.to_bits());
        }
        // A model parameter: not tied to any entity.
        if class == ComponentClass::Param {
            return Ok(self.param_ids[&target.component].to_bits());
        }
        // A grid field cell: the linear index rides in the offset.
        if class == ComponentClass::Field {
            let f = &self.field_ids[&target.component];
            // Grid-cell access: the linear `[k][j][i]` index rides in the
            // offset (the interpreter folds `(i, j + k·height)` into it).
            let idx = (target.offset / field::STATE_SLOT_BYTES) as usize;
            if idx >= f.cells().len() {
                return Err(pwe_api::Error {
                    status: pwe_api::Status::Invalid,
                    detail: 7,
                    byte_offset: 0,
                });
            }
            return Ok(self
                .field_overlay
                .get(&target.component)
                .map(|c| c[idx])
                .unwrap_or_else(|| f.value_linear(idx))
                .to_bits());
        }
        // An unresolved reference with no entity behind it.
        Ok(0.0f64.to_bits())
    }
}

impl EirRuntime for SceneRuntime<'_> {
    fn read_field(&self, target: ComponentRef) -> Result<u64> {
        self.read_field_impl(target, true)
    }
    fn read_committed_field(&self, target: ComponentRef) -> Result<u64> {
        self.read_field_impl(target, false)
    }
    fn commit_barrier(&mut self) {
        let drained = std::mem::take(&mut self.pending);
        self.committed.extend(drained);
        self.committed_components.clear();
        self.committed_components
            .extend(self.committed.keys().map(|(_, c, _)| *c));
        self.committed_components.sort_unstable();
        self.committed_components.dedup();
    }
    fn write_field(&mut self, target: ComponentRef, value: u64) {
        // Grid cells go to the dense per-field overlay (RFC-0037); the
        // interpreter still records the `WorldWrite`, so `apply_writes` and the
        // cross-backend write comparison are unchanged.
        if let Some(f) = self.field_ids.get(&target.component) {
            let idx = (target.offset / field::STATE_SLOT_BYTES) as usize;
            let cells = self
                .field_overlay
                .entry(target.component)
                .or_insert_with(|| f.cells().to_vec());
            if let Some(c) = cells.get_mut(idx) {
                *c = f64::from_bits(value);
            }
            return;
        }
        let key = (target.entity, target.component, target.offset);
        self.pending.insert(key, value);
    }
    fn query_neighbor_count(&self, entity: u128, radius: f64) -> Result<u64> {
        let origin = self.position_of(entity)?;
        let mut n = 0u64;
        // Deterministic scan: BTreeMap iteration is sorted by entity id.
        for (&id, e) in &self.scene.entities {
            if id.0 == entity || e.camera.is_some() {
                continue;
            }
            if origin.distance(self.effective_position(e, id.0)) <= radius {
                n += 1;
            }
        }
        Ok(n)
    }
    fn query_nearest_dist(&self, entity: u128) -> Result<u64> {
        let origin = self.position_of(entity)?;
        let mut best = f64::MAX;
        for (&id, e) in &self.scene.entities {
            if id.0 == entity || e.camera.is_some() {
                continue;
            }
            let d = origin.distance(self.effective_position(e, id.0));
            if d < best {
                best = d;
            }
        }
        Ok(best.to_bits())
    }
    fn query_neighbor_mean(&self, entity: u128, slot: u32, radius: f64) -> Result<f64> {
        let origin = self.position_of(entity)?;
        let mut sum = 0.0;
        let mut n = 0u64;
        for (&id, e) in &self.scene.entities {
            if id.0 == entity || e.camera.is_some() {
                continue;
            }
            if origin.distance(self.effective_position(e, id.0)) > radius {
                continue;
            }
            // Read the neighbor's State slot from the committed snapshot, so
            // every entity of a system sees the same neighbor positions.
            let raw = self.read_committed_field(crate::eir::ComponentRef {
                entity: id.0,
                component: state_id(),
                offset: slot.wrapping_mul(field::STATE_SLOT_BYTES),
            })?;
            sum += f64::from_bits(raw);
            n += 1;
        }
        Ok(if n == 0 { 0.0 } else { sum / n as f64 })
    }
    fn query_nearest_offset(&self, entity: u128) -> Result<(f64, f64, f64)> {
        let origin = self.position_of(entity)?;
        let mut best = f64::MAX;
        let mut off = (0.0, 0.0, 0.0);
        for (&id, e) in &self.scene.entities {
            if id.0 == entity || e.camera.is_some() {
                continue;
            }
            let p = self.effective_position(e, id.0);
            let d = origin.distance(p);
            if d < best {
                best = d;
                off = (p.x - origin.x, p.y - origin.y, p.z - origin.z);
            }
        }
        Ok(off)
    }
    fn field_laplacian(
        &self,
        component: ComponentTypeId,
        i: f64,
        j: f64,
        _width: f64,
    ) -> Result<f64> {
        let f = self.field_ids.get(&component).ok_or(pwe_api::Error {
            status: pwe_api::Status::HandleStale,
            detail: 6,
            byte_offset: 0,
        })?;
        let (w, h, d) = (f.width, f.height, f.depth);
        // The caller encodes `(j, k)` as `j + k·height` (the same packing the
        // linear index uses), so recover `j` and `k` from the field's geometry.
        let j_lin = j as usize;
        let ii = i as usize;
        let kk = j_lin.checked_div(h).unwrap_or(0);
        let jj = j_lin.checked_rem(h).unwrap_or(0);
        if ii >= w || jj >= h || kk >= d {
            return Err(pwe_api::Error {
                status: pwe_api::Status::Invalid,
                detail: 7,
                byte_offset: 0,
            });
        }
        // The Field's zero-flux stencil (off-edge neighbors = center), scaled
        // by 1/dx²; each cell prefers any in-interpretation write (the same
        // overlay `read_field` sees).
        let overlay = self.field_overlay.get(&component);
        let cell = |ci: usize, cj: usize, ck: usize| -> f64 {
            let idx = (ck * h + cj) * w + ci;
            match overlay {
                Some(c) => c[idx],
                None => f.value_linear(idx),
            }
        };
        let center = cell(ii, jj, kk);
        let left = if ii > 0 { cell(ii - 1, jj, kk) } else { center };
        let right = if ii + 1 < w {
            cell(ii + 1, jj, kk)
        } else {
            center
        };
        let up = if jj > 0 { cell(ii, jj - 1, kk) } else { center };
        let down = if jj + 1 < h {
            cell(ii, jj + 1, kk)
        } else {
            center
        };
        let back = if kk > 0 { cell(ii, jj, kk - 1) } else { center };
        let front = if kk + 1 < d {
            cell(ii, jj, kk + 1)
        } else {
            center
        };
        // 6-point stencil throughout; for a 2D slice the two off-edge z-terms
        // equal the centre, collapsing to the 5-point `−4·centre` form.
        Ok((left + right + up + down + back + front - 6.0 * center) / (f.dx * f.dx))
    }
    fn field_diffuse(&mut self, component: ComponentTypeId, rate: f64) -> Result<()> {
        let (w, h, d, dx) = self.field_shape(component)?;
        let cur = self.effective_cells(component)?;
        let dx2 = dx * dx;
        // Optional Metal GPU path (approximate f32); falls back to the CPU loop.
        #[cfg(all(feature = "gpu", target_os = "macos"))]
        if let Some(gpu) = self.gpu {
            let out = gpu.diffuse(&cur, w, h, d, rate, dx2)?;
            self.field_overlay.insert(component, out);
            return Ok(());
        }
        let mut out = vec![0.0f64; cur.len()];
        for k in 0..d {
            for j in 0..h {
                let row = (k * h + j) * w;
                if w > 2 {
                    // Branch-free interior (unit-stride reads) — autovectorized
                    // by LLVM. Off-edge neighbour rows fall back to `row` (==
                    // centre for the zero-flux stencil).
                    let ui = if j > 0 { row - w } else { row };
                    let di = if j + 1 < h { row + w } else { row };
                    let bi = if k > 0 { row - w * h } else { row };
                    let fi = if k + 1 < d { row + w * h } else { row };
                    for i in 1..w - 1 {
                        let c = cur[row + i];
                        let lap = (cur[row + i - 1]
                            + cur[row + i + 1]
                            + cur[ui + i]
                            + cur[di + i]
                            + cur[bi + i]
                            + cur[fi + i]
                            - 6.0 * c)
                            / dx2;
                        out[row + i] = c + rate * lap;
                    }
                }
                // The two i-edges (bounds-checked).
                out[row] = cur[row] + rate * stencil_laplacian(&cur, w, h, d, dx2, 0, j, k);
                if w > 1 {
                    out[row + w - 1] = cur[row + w - 1]
                        + rate * stencil_laplacian(&cur, w, h, d, dx2, w - 1, j, k);
                }
            }
        }
        self.field_overlay.insert(component, out);
        Ok(())
    }

    fn field_wave(
        &mut self,
        component: ComponentTypeId,
        prev: ComponentTypeId,
        cfl: f64,
        damping: f64,
        absorb: f64,
        absorb_width: f64,
    ) -> Result<()> {
        let (w, h, d) = self.field_dims(component)?;
        let cur = self.effective_cells(component)?;
        let prev_cells = self.effective_cells(prev)?;
        if cur.len() != prev_cells.len() {
            return Err(pwe_api::Error {
                status: pwe_api::Status::Invalid,
                detail: 7,
                byte_offset: 0,
            });
        }
        let (_, _, _, dx) = self.field_shape(component)?;
        let keep = damping.clamp(0.0, 1.0);
        let ab = absorb.clamp(0.0, 0.5);
        let aw = absorb_width;
        let mut out = vec![0.0f64; cur.len()];
        let mut new_prev = vec![0.0f64; cur.len()];
        let dx2 = dx * dx;
        for k in 0..d {
            for j in 0..h {
                for i in 0..w {
                    let idx = (k * h + j) * w + i;
                    let lap = stencil_laplacian(&cur, w, h, d, dx2, i, j, k);
                    let c = cur[idx];
                    let p = prev_cells[idx];
                    let mut nv = (2.0 * c - p) * keep + cfl * lap;
                    let mut edge = f64::MAX;
                    if w > 2 {
                        edge = edge.min(i.min(w - 1 - i) as f64);
                    }
                    if h > 2 {
                        edge = edge.min(j.min(h - 1 - j) as f64);
                    }
                    if d > 2 {
                        edge = edge.min(k.min(d - 1 - k) as f64);
                    }
                    let gamma = if aw > 0.0 && edge < aw {
                        ab * (1.0 - edge / aw)
                    } else {
                        0.0
                    };
                    if gamma > 0.0 {
                        nv -= gamma * (c - p);
                    }
                    out[idx] = nv;
                    new_prev[idx] = c;
                }
            }
        }
        self.field_overlay.insert(component, out);
        self.field_overlay.insert(prev, new_prev);
        Ok(())
    }

    fn find_free_slot(&self, base: u128, count: u32) -> Result<f64> {
        Ok(self.free_slot_scan(base, count))
    }

    fn spawn_into(
        &mut self,
        base: u128,
        count: u32,
        caller: u128,
    ) -> Result<(f64, Vec<crate::eir::WorldWrite>)> {
        self.spawn_slot(base, count, caller)
    }

    fn field_poisson(
        &mut self,
        component: ComponentTypeId,
        source: Option<ComponentTypeId>,
        iters: u32,
        scale: f64,
    ) -> Result<()> {
        let (w, h, d, dx) = self.field_shape(component)?;
        let snapshot = self.effective_cells(component)?;
        let src = match source {
            Some(sc) => Some(self.effective_cells(sc)?),
            None => None,
        };
        self.field_overlay.insert(component, snapshot);
        let div = if d > 1 { 6.0 } else { 4.0 };
        let rhs_scale = dx * dx * scale;
        let k_range: Vec<usize> = if d > 1 {
            (1..d.saturating_sub(1)).collect()
        } else {
            vec![0]
        };
        let cells = self
            .field_overlay
            .get_mut(&component)
            .ok_or(pwe_api::Error {
                status: pwe_api::Status::HandleStale,
                detail: 6,
                byte_offset: 0,
            })?;
        for _ in 0..iters {
            for &k in &k_range {
                for j in 1..h.saturating_sub(1) {
                    for i in 1..w.saturating_sub(1) {
                        let at = |ci: usize, cj: usize, ck: usize| (ck * h + cj) * w + ci;
                        let mut sum = 0.0;
                        sum += cells[at(i - 1, j, k)];
                        sum += cells[at(i + 1, j, k)];
                        sum += cells[at(i, j - 1, k)];
                        sum += cells[at(i, j + 1, k)];
                        if d > 1 {
                            sum += cells[at(i, j, k - 1)];
                            sum += cells[at(i, j, k + 1)];
                        }
                        let rho = src.as_ref().map(|s| s[at(i, j, k)]).unwrap_or(0.0);
                        cells[at(i, j, k)] = (sum - rho * rhs_scale) / div;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Shift every SSA result/operand id in a function body by `k`, leaving
/// instruction-index operands (`Br`/`CondBr` targets, `Call` function ids)
/// untouched. Used to make room for the RFC-0038 active-guard prologue.
fn shift_ssa(instrs: &mut [crate::eir::Instruction], ssa: u32, ip: u32) {
    use crate::eir::Opcode;
    for i in instrs.iter_mut() {
        if i.result_id != 0 {
            i.result_id += ssa;
        }
        match i.opcode {
            // `Br` target is an instruction index.
            Opcode::Br => {
                if let Some(o) = i.operands.get_mut(0) {
                    *o += ip;
                }
            }
            // `CondBr`: operand 0 is the SSA condition, operands 1/2 are
            // instruction-index targets.
            Opcode::CondBr => {
                if let Some(o) = i.operands.get_mut(0) {
                    *o += ssa;
                }
                for o in i.operands.iter_mut().skip(1) {
                    *o += ip;
                }
            }
            // `Call`: operand 0 is a function id, the rest are SSA args.
            Opcode::Call => {
                for o in i.operands.iter_mut().skip(1) {
                    *o += ssa;
                }
            }
            // Field-opcode operands are SSA register ids; generic shift.
            _ => {
                for o in i.operands.iter_mut() {
                    *o += ssa;
                }
            }
        }
    }
}

/// RFC-0038: prepend `if !active(entity) { return }` to a lowered pool-slot
/// function, shifting the body's SSA ids by the three prologue registers.
pub fn prepend_active_guard(entity: u128, instrs: &mut Vec<crate::eir::Instruction>) {
    use crate::eir::{Immediate, Instruction, Opcode, ValueType};
    let body_len = instrs.len() as u32;
    shift_ssa(instrs, 3, 4);
    // After the 4-instruction prologue the body occupies `[4, 4+body_len)`; a
    // dedicated trailing `Return` (appended below) is the inactive branch
    // target, so no block ends without a terminator.
    let ret_idx = body_len + 4;
    let prologue = vec![
        Instruction {
            opcode: Opcode::Const,
            result_id: 1,
            result_type: Some(ValueType::F64),
            operands: vec![],
            constant: Some(Immediate::F64(0.0)),
            target: None,
        },
        Instruction {
            opcode: Opcode::ReadView,
            result_id: 2,
            result_type: Some(ValueType::F64),
            operands: vec![],
            constant: None,
            target: Some(cr(entity, active_id(), 0)),
        },
        Instruction {
            opcode: Opcode::Eq,
            result_id: 3,
            result_type: Some(ValueType::Bool),
            operands: vec![2, 1],
            constant: None,
            target: None,
        },
        Instruction {
            opcode: Opcode::CondBr,
            result_id: 0,
            result_type: None,
            operands: vec![3, ret_idx, 4],
            constant: None,
            target: None,
        },
    ];
    instrs.push(Instruction {
        opcode: Opcode::Return,
        result_id: 0,
        result_type: None,
        operands: vec![],
        constant: None,
        target: None,
    });
    instrs.splice(0..0, prologue);
}

/// The Field zero-flux Laplacian over a flat `[k][j][i]` slice, inlined for the
/// bulk sweeps so the per-cell map lookups of `field_laplacian` vanish. Identical
/// arithmetic to `field_laplacian` (off-edge neighbours equal the centre).
#[allow(clippy::too_many_arguments)]
#[inline]
fn stencil_laplacian(
    cur: &[f64],
    w: usize,
    h: usize,
    d: usize,
    dx2: f64,
    i: usize,
    j: usize,
    k: usize,
) -> f64 {
    let idx = |ci: usize, cj: usize, ck: usize| (ck * h + cj) * w + ci;
    let center = cur[idx(i, j, k)];
    let left = if i > 0 { cur[idx(i - 1, j, k)] } else { center };
    let right = if i + 1 < w {
        cur[idx(i + 1, j, k)]
    } else {
        center
    };
    let up = if j > 0 { cur[idx(i, j - 1, k)] } else { center };
    let down = if j + 1 < h {
        cur[idx(i, j + 1, k)]
    } else {
        center
    };
    let back = if k > 0 { cur[idx(i, j, k - 1)] } else { center };
    let front = if k + 1 < d {
        cur[idx(i, j, k + 1)]
    } else {
        center
    };
    (left + right + up + down + back + front - 6.0 * center) / dx2
}

/// RFC-0037: write dense field overlays back into the authoritative scene's
/// grid fields — the sole path by which a bulk sweep reaches the scene.
pub fn flush_overlays(
    scene: &mut Scene,
    overlays: &std::collections::BTreeMap<ComponentTypeId, Vec<f64>>,
) {
    for (component, cells) in overlays {
        for (name, f) in scene.fields.iter_mut() {
            if field_component_id(name) == *component && cells.len() == f.cells().len() {
                f.set_cells(cells);
                break;
            }
        }
    }
}

impl SceneRuntime<'_> {
    /// `(width, height, depth)` of a registered grid field.
    fn field_dims(&self, component: ComponentTypeId) -> Result<(usize, usize, usize)> {
        let f = self.field_ids.get(&component).ok_or(pwe_api::Error {
            status: pwe_api::Status::HandleStale,
            detail: 6,
            byte_offset: 0,
        })?;
        Ok((f.width, f.height, f.depth))
    }

    /// `(width, height, depth, dx)` of a registered grid field.
    fn field_shape(&self, component: ComponentTypeId) -> Result<(usize, usize, usize, f64)> {
        let f = self.field_ids.get(&component).ok_or(pwe_api::Error {
            status: pwe_api::Status::HandleStale,
            detail: 6,
            byte_offset: 0,
        })?;
        Ok((f.width, f.height, f.depth, f.dx))
    }

    /// The current effective cells of `component`: the dense overlay once it has
    /// been touched, else a snapshot copy of the authoritative field.
    fn effective_cells(&self, component: ComponentTypeId) -> Result<Vec<f64>> {
        if let Some(c) = self.field_overlay.get(&component) {
            return Ok(c.clone());
        }
        self.field_ids
            .get(&component)
            .map(|f| f.cells().to_vec())
            .ok_or(pwe_api::Error {
                status: pwe_api::Status::HandleStale,
                detail: 6,
                byte_offset: 0,
            })
    }

    /// RFC-0038: the lowest-id inactive slot in `base..base+count`, or `0` when
    /// the pool is full. Deterministic ascending scan; reads this step's pending
    /// `active` writes first, then the scene, so two spawns in one step cannot
    /// pick the same slot.
    pub fn free_slot_scan(&self, base: u128, count: u32) -> f64 {
        for k in 0..count as u128 {
            let id = base + k;
            let pending = self.pending.get(&(id, active_id(), 0)).map(|v| *v != 0);
            let active = match pending {
                Some(a) => a,
                None => self.entity(id).map(|e| e.active).unwrap_or(false),
            };
            if !active {
                return id as f64;
            }
        }
        0.0
    }

    /// RFC-0038: activate one free slot and copy `caller`'s state into it,
    /// emitting the ordered writes and mirroring them into the pending overlay
    /// so a same-step second spawn cannot reuse the slot.
    pub fn spawn_slot(
        &mut self,
        base: u128,
        count: u32,
        caller: u128,
    ) -> Result<(f64, Vec<crate::eir::WorldWrite>)> {
        let slot = self.free_slot_scan(base, count);
        if slot == 0.0 {
            return Ok((0.0, Vec::new()));
        }
        let slot_id = slot as u128;
        let mut writes = Vec::new();
        writes.push(crate::eir::WorldWrite {
            entity: slot_id,
            component: active_id(),
            offset: 0,
            value: 1.0f64.to_bits(),
        });
        let caller_state = self
            .entity(caller)
            .and_then(|e| e.state.as_ref())
            .map(|s| s.values.clone())
            .unwrap_or_default();
        let slot_arity = self
            .entity(slot_id)
            .and_then(|e| e.state.as_ref())
            .map(|s| s.values.len())
            .unwrap_or(0);
        for (i, value) in caller_state.iter().take(slot_arity).enumerate() {
            writes.push(crate::eir::WorldWrite {
                entity: slot_id,
                component: state_id(),
                offset: (i as u32) * field::STATE_SLOT_BYTES,
                value: value.to_bits(),
            });
        }
        for w in &writes {
            self.write_field(
                ComponentRef {
                    entity: w.entity,
                    component: w.component,
                    offset: w.offset,
                },
                w.value,
            );
        }
        Ok((slot, writes))
    }

    /// RFC-0037: the dense per-field overlays touched this step (for the
    /// cross-backend equality check).
    pub fn field_overlays(&self) -> &std::collections::BTreeMap<ComponentTypeId, Vec<f64>> {
        &self.field_overlay
    }

    /// RFC-0037: take the dense overlays for flushing into the authoritative
    /// scene once a step has been verified (`mem::take`, no copy).
    pub fn take_overlays(&mut self) -> std::collections::BTreeMap<ComponentTypeId, Vec<f64>> {
        std::mem::take(&mut self.field_overlay)
    }

    /// Position of a scene entity by id: its `Transform`, or `state[0..2]` for
    /// state-only bodies (the same convention the viewer uses).
    fn position_of(&self, entity: u128) -> Result<Vec3> {
        let e = self.entity(entity).ok_or(pwe_api::Error {
            status: pwe_api::Status::HandleStale,
            detail: 1,
            byte_offset: 0,
        })?;
        Ok(self.effective_position(e, entity))
    }
    /// A body's position, preferring any position written earlier in this
    /// interpretation (the write overlay), then `Transform`, then `state[0..2]`.
    fn effective_position(&self, e: &crate::scene::Entity, entity: u128) -> Vec3 {
        // State-slot reads prefer the committed (start-of-system) snapshot.
        let slot = |i: usize| -> Option<f64> {
            self.committed
                .get(&(entity, self.ids.state, field::state_slot(i)))
                .map(|v| f64::from_bits(*v))
                .or_else(|| e.state.as_ref().and_then(|st| st.values.get(i).copied()))
        };
        let base = match e.transform.map(|t| t.position) {
            Some(p) => p,
            None => Vec3::new(
                slot(0).unwrap_or(0.0),
                slot(1).unwrap_or(0.0),
                slot(2).unwrap_or(0.0),
            ),
        };
        let px = self
            .committed
            .get(&(entity, self.ids.transform, field::POS_X))
            .map(|v| f64::from_bits(*v));
        let py = self
            .committed
            .get(&(entity, self.ids.transform, field::POS_Y))
            .map(|v| f64::from_bits(*v));
        let pz = self
            .committed
            .get(&(entity, self.ids.transform, field::POS_Z))
            .map(|v| f64::from_bits(*v));
        Vec3::new(
            px.unwrap_or(base.x),
            py.unwrap_or(base.y),
            pz.unwrap_or(base.z),
        )
    }
}

/// Lowered physics: a function per dynamic entity that (a) integrates gravity
/// into velocity.y, then (b) integrates velocity.y into position.y.
pub struct LoweredPhysics {
    pub module: EirModule,
    pub entities: Vec<u128>,
    pub dt: f64,
}

/// Builds the EIR program for gravity+position integration of `entities`.
pub fn lower_physics(entities: &[u128], gravity_y: f64, dt: f64) -> LoweredPhysics {
    let mut functions = Vec::with_capacity(entities.len());
    let mut lowered_entities = Vec::with_capacity(entities.len());
    for (index, entity) in entities.iter().enumerate() {
        let mut instrs: Vec<Instruction> = Vec::new();
        let mut next = 1u32;

        // r1 = gravity * dt
        instrs.push(Instruction {
            opcode: Opcode::Const,
            result_id: next,
            result_type: Some(ValueType::F64),
            operands: vec![],
            constant: Some(crate::eir::Immediate::F64(gravity_y * dt)),
            target: None,
        });
        next += 1;

        // r2 = ReadView(velocity.y)
        instrs.push(Instruction {
            opcode: Opcode::ReadView,
            result_id: next,
            result_type: Some(ValueType::F64),
            operands: vec![],
            constant: None,
            target: Some(ComponentRef {
                entity: *entity,
                component: velocity_id(),
                offset: field::VEL_Y,
            }),
        });
        next += 1;

        // r3 = r2 + r1  (velocity.y += gravity*dt)
        let vel = next;
        instrs.push(Instruction {
            opcode: Opcode::Add,
            result_id: next,
            result_type: Some(ValueType::F64),
            operands: vec![vel - 1, vel - 2],
            constant: None,
            target: None,
        });
        next += 1;

        // WriteView(velocity.y, r3)
        instrs.push(Instruction {
            opcode: Opcode::WriteView,
            result_id: 0,
            result_type: None,
            operands: vec![vel],
            constant: None,
            target: Some(ComponentRef {
                entity: *entity,
                component: velocity_id(),
                offset: field::VEL_Y,
            }),
        });

        // r4 = ReadView(position.y)
        let pos = next;
        instrs.push(Instruction {
            opcode: Opcode::ReadView,
            result_id: next,
            result_type: Some(ValueType::F64),
            operands: vec![],
            constant: None,
            target: Some(ComponentRef {
                entity: *entity,
                component: transform_id(),
                offset: field::POS_Y,
            }),
        });
        next += 1;

        // r5 = ReadView(velocity.y) again
        let vel2 = next;
        instrs.push(Instruction {
            opcode: Opcode::ReadView,
            result_id: next,
            result_type: Some(ValueType::F64),
            operands: vec![],
            constant: None,
            target: Some(ComponentRef {
                entity: *entity,
                component: velocity_id(),
                offset: field::VEL_Y,
            }),
        });
        next += 1;

        // r6 = const dt
        let const_dt = next;
        instrs.push(Instruction {
            opcode: Opcode::Const,
            result_id: next,
            result_type: Some(ValueType::F64),
            operands: vec![],
            constant: Some(crate::eir::Immediate::F64(dt)),
            target: None,
        });
        next += 1;

        // r7 = r5 * dt
        let mul = next;
        instrs.push(Instruction {
            opcode: Opcode::Mul,
            result_id: next,
            result_type: Some(ValueType::F64),
            operands: vec![vel2, const_dt],
            constant: None,
            target: None,
        });
        next += 1;

        // r8 = r4 + r7  (position.y += velocity.y*dt)
        let new_pos = next;
        instrs.push(Instruction {
            opcode: Opcode::Add,
            result_id: next,
            result_type: Some(ValueType::F64),
            operands: vec![pos, mul],
            constant: None,
            target: None,
        });

        // WriteView(position.y, r7)
        instrs.push(Instruction {
            opcode: Opcode::WriteView,
            result_id: 0,
            result_type: None,
            operands: vec![new_pos],
            constant: None,
            target: Some(ComponentRef {
                entity: *entity,
                component: transform_id(),
                offset: field::POS_Y,
            }),
        });

        // Return
        instrs.push(Instruction {
            opcode: Opcode::Return,
            result_id: 0,
            result_type: None,
            operands: vec![],
            constant: None,
            target: None,
        });

        functions.push(Function {
            id: index as u64 + 1,
            effect_mask: crate::eir::EIR_EFFECT_READ_WORLD | crate::eir::EIR_EFFECT_WRITE_WORLD,
            argument_count: 0,
            instructions: instrs,
        });
        lowered_entities.push(*entity);
    }

    let module = EirModule {
        module_hash: Hash256([0; 32]),
        schema_set_hash: Hash256([0; 32]),
        domain_ir_hash: Hash256([0; 32]),
        target_kind: 0,
        functions,
    };
    LoweredPhysics {
        module,
        entities: lowered_entities,
        dt,
    }
}

/// A high-level, reusable component system that lowers to EIR. Each system is
/// expressed as a sequence of typed EIR instructions over `Scene` components —
/// the host never mutates component state directly during Compute.
pub trait EirSystem {
    /// Human-readable system name (stable Domain IR id basis).
    fn name(&self) -> &'static str;
    /// Appends this system's lowering for one entity to `out`.
    fn lower_entity(&self, entity: u128, out: &mut Vec<Instruction>);
    /// RFC-0038: whether this system's per-entity function must be guarded by
    /// the entity's `active` flag (false for `despawn`, which must still run to
    /// clear slots).
    fn guards_pool_slots(&self) -> bool {
        true
    }
}

/// Gravity system: `velocity.y += gravity_y * dt`.
pub struct GravitySystem {
    pub gravity_y: f64,
    pub dt: f64,
}
impl EirSystem for GravitySystem {
    fn name(&self) -> &'static str {
        "physics.gravity"
    }
    fn lower_entity(&self, entity: u128, out: &mut Vec<Instruction>) {
        let mut next = out.iter().map(|i| i.result_id).max().unwrap_or(0) + 1;
        let gdt = crate::eir::Immediate::F64(self.gravity_y * self.dt);
        // const gdt
        out.push(instr(
            Opcode::Const,
            next,
            Some(ValueType::F64),
            vec![],
            Some(gdt),
            None,
        ));
        let const_id = next;
        next += 1;
        // RFC-0049: `gravity_y·dt` is this step's advance, so it scales with
        // the clock instead of staying baked at the declared `dt`.
        let const_id = scaled_dt_reg(const_id, &mut next, out);
        // read vel.y
        out.push(instr(
            Opcode::ReadView,
            next,
            Some(ValueType::F64),
            vec![],
            None,
            Some(cr(entity, velocity_id(), field::VEL_Y)),
        ));
        let vel_id = next;
        next += 1;
        // vel + gdt
        out.push(instr(
            Opcode::Add,
            next,
            Some(ValueType::F64),
            vec![vel_id, const_id],
            None,
            None,
        ));
        let sum_id = next;
        // write vel.y
        out.push(instr(
            Opcode::WriteView,
            0,
            None,
            vec![sum_id],
            None,
            Some(cr(entity, velocity_id(), field::VEL_Y)),
        ));
        // return
        out.push(instr(Opcode::Return, 0, None, vec![], None, None));
    }
}

/// A constant force (acceleration) applied to every dynamic body each step:
/// `velocity += force * dt` on each axis. Models wind, propulsion, or a drift.
pub struct ForceSystem {
    pub ax: f64,
    pub ay: f64,
    pub az: f64,
    pub dt: f64,
}
impl EirSystem for ForceSystem {
    fn name(&self) -> &'static str {
        "physics.force"
    }
    fn lower_entity(&self, entity: u128, out: &mut Vec<Instruction>) {
        // velocity.<axis> += force.<axis> * dt for each of x, y, z.
        for (offset, a) in [
            (field::VEL_X, self.ax),
            (field::VEL_Y, self.ay),
            (field::VEL_Z, self.az),
        ] {
            if a == 0.0 {
                continue;
            }
            let mut next = out.iter().map(|i| i.result_id).max().unwrap_or(0) + 1;
            out.push(instr(
                Opcode::Const,
                next,
                Some(ValueType::F64),
                vec![],
                Some(crate::eir::Immediate::F64(a * self.dt)),
                None,
            ));
            let delta_id = next;
            next += 1;
            // RFC-0049: `a·dt` is this step's advance — scale it with the clock.
            let delta_id = scaled_dt_reg(delta_id, &mut next, out);
            out.push(instr(
                Opcode::ReadView,
                next,
                Some(ValueType::F64),
                vec![],
                None,
                Some(cr(entity, velocity_id(), offset)),
            ));
            let vel_id = next;
            next += 1;
            out.push(instr(
                Opcode::Add,
                next,
                Some(ValueType::F64),
                vec![vel_id, delta_id],
                None,
                None,
            ));
            let sum_id = next;
            out.push(instr(
                Opcode::WriteView,
                0,
                None,
                vec![sum_id],
                None,
                Some(cr(entity, velocity_id(), offset)),
            ));
        }
        out.push(instr(Opcode::Return, 0, None, vec![], None, None));
    }
}

/// A user-defined linear dynamical system over generic state slots:
///
/// ```text
///   state'[i] = Σ_j  coeff[i][j] · state[j]  +  offset[i]
/// ```
///
/// `coeff[i]` has one entry per state slot plus a final constant offset. This
/// single system expresses a large class of physical phenomena — harmonic
/// oscillators (springs), radioactive decay, population growth, mixing, RLC
/// circuits, damped motion — entirely from source-declared matrices. Updates
/// are explicit Euler: all slots are read first, then written, so coupling is
/// simultaneous.
pub struct LinearSystem {
    pub rows: Vec<Vec<f64>>,
    pub slots: usize,
    pub dt: f64,
}
impl EirSystem for LinearSystem {
    fn name(&self) -> &'static str {
        "physics.linear"
    }
    fn lower_entity(&self, entity: u128, out: &mut Vec<Instruction>) {
        // Read every slot once into registers first (simultaneous update).
        let mut slot_regs: Vec<u32> = Vec::with_capacity(self.slots);
        for i in 0..self.slots {
            let next = out.iter().map(|x| x.result_id).max().unwrap_or(0) + 1;
            out.push(instr(
                Opcode::ReadView,
                next,
                Some(ValueType::F64),
                vec![],
                None,
                Some(cr(entity, state_id(), field::state_slot(i))),
            ));
            slot_regs.push(next);
        }
        for (i, row) in self.rows.iter().enumerate() {
            if i >= self.slots {
                break;
            }
            // delta = dt·offset + Σ_j dt·coeff[i][j]·state[j]
            let mut next = out.iter().map(|x| x.result_id).max().unwrap_or(0) + 1;
            let acc = next;
            out.push(instr(
                Opcode::Const,
                acc,
                Some(ValueType::F64),
                vec![],
                Some(crate::eir::Immediate::F64(
                    row.get(self.slots).copied().unwrap_or(0.0) * self.dt,
                )),
                None,
            ));
            next += 1;
            // RFC-0049: both parts of the delta are step advances, so both
            // scale with the clock rather than staying at the declared `dt`.
            let mut acc = scaled_dt_reg(acc, &mut next, out);
            for (j, &state_reg) in slot_regs.iter().enumerate() {
                let coeff = row.get(j).copied().unwrap_or(0.0);
                if coeff == 0.0 {
                    continue;
                }
                next += 1;
                // dt·coeff
                out.push(instr(
                    Opcode::Const,
                    next,
                    Some(ValueType::F64),
                    vec![],
                    Some(crate::eir::Immediate::F64(coeff * self.dt)),
                    None,
                ));
                let c_id = next;
                next += 1;
                let c_id = scaled_dt_reg(c_id, &mut next, out);
                // dt·coeff·state[j]
                out.push(instr(
                    Opcode::Mul,
                    next,
                    Some(ValueType::F64),
                    vec![state_reg, c_id],
                    None,
                    None,
                ));
                let term_id = next;
                next += 1;
                // delta += term
                out.push(instr(
                    Opcode::Add,
                    next,
                    Some(ValueType::F64),
                    vec![acc, term_id],
                    None,
                    None,
                ));
                acc = next;
            }
            next += 1;
            // new = state[i] + delta  (explicit Euler)
            out.push(instr(
                Opcode::Add,
                next,
                Some(ValueType::F64),
                vec![slot_regs[i], acc],
                None,
                None,
            ));
            let new_val = next;
            // write state[i] = new
            out.push(instr(
                Opcode::WriteView,
                0,
                None,
                vec![new_val],
                None,
                Some(cr(entity, state_id(), field::state_slot(i))),
            ));
        }
        out.push(instr(Opcode::Return, 0, None, vec![], None, None));
    }
}

/// Integrate system (semi-implicit Euler): `position += velocity * dt` on each
/// axis.
pub struct IntegrateSystem {
    pub dt: f64,
}
impl EirSystem for IntegrateSystem {
    fn name(&self) -> &'static str {
        "physics.integrate"
    }
    fn lower_entity(&self, entity: u128, out: &mut Vec<Instruction>) {
        for (pos_off, vel_off) in [
            (field::POS_X, field::VEL_X),
            (field::POS_Y, field::VEL_Y),
            (field::POS_Z, field::VEL_Z),
        ] {
            let mut next = out.iter().map(|i| i.result_id).max().unwrap_or(0) + 1;
            // read pos.<axis>
            out.push(instr(
                Opcode::ReadView,
                next,
                Some(ValueType::F64),
                vec![],
                None,
                Some(cr(entity, transform_id(), pos_off)),
            ));
            let pos_id = next;
            next += 1;
            // read vel.<axis>
            out.push(instr(
                Opcode::ReadView,
                next,
                Some(ValueType::F64),
                vec![],
                None,
                Some(cr(entity, velocity_id(), vel_off)),
            ));
            let vel_id = next;
            next += 1;
            // const dt
            out.push(instr(
                Opcode::Const,
                next,
                Some(ValueType::F64),
                vec![],
                Some(crate::eir::Immediate::F64(self.dt)),
                None,
            ));
            let dt_id = next;
            next += 1;
            // RFC-0049: `vel·dt` is the displacement this step advances, so the
            // integration scales with the clock.
            let dt_id = scaled_dt_reg(dt_id, &mut next, out);
            // vel * dt
            out.push(instr(
                Opcode::Mul,
                next,
                Some(ValueType::F64),
                vec![vel_id, dt_id],
                None,
                None,
            ));
            let disp_id = next;
            next += 1;
            // pos + disp
            out.push(instr(
                Opcode::Add,
                next,
                Some(ValueType::F64),
                vec![pos_id, disp_id],
                None,
                None,
            ));
            let new_pos = next;
            // write pos.<axis>
            out.push(instr(
                Opcode::WriteView,
                0,
                None,
                vec![new_pos],
                None,
                Some(cr(entity, transform_id(), pos_off)),
            ));
        }
        // return
        out.push(instr(Opcode::Return, 0, None, vec![], None, None));
    }
}

/// Damping system: `velocity *= factor` on each axis (linear drag).
pub struct DampingSystem {
    pub factor: f64,
}
impl EirSystem for DampingSystem {
    fn name(&self) -> &'static str {
        "physics.damping"
    }
    fn lower_entity(&self, entity: u128, out: &mut Vec<Instruction>) {
        for offset in [field::VEL_X, field::VEL_Y, field::VEL_Z] {
            let mut next = out.iter().map(|i| i.result_id).max().unwrap_or(0) + 1;
            out.push(instr(
                Opcode::ReadView,
                next,
                Some(ValueType::F64),
                vec![],
                None,
                Some(cr(entity, velocity_id(), offset)),
            ));
            let vel_id = next;
            next += 1;
            out.push(instr(
                Opcode::Const,
                next,
                Some(ValueType::F64),
                vec![],
                Some(crate::eir::Immediate::F64(self.factor)),
                None,
            ));
            let factor_id = next;
            next += 1;
            out.push(instr(
                Opcode::Mul,
                next,
                Some(ValueType::F64),
                vec![vel_id, factor_id],
                None,
                None,
            ));
            let scaled_id = next;
            out.push(instr(
                Opcode::WriteView,
                0,
                None,
                vec![scaled_id],
                None,
                Some(cr(entity, velocity_id(), offset)),
            ));
        }
        out.push(instr(Opcode::Return, 0, None, vec![], None, None));
    }
}

/// Ground-contact system (RFC-0008 contact stage) lowered to EIR: if the body's
/// position drops below y=0, clamp it to 0 and reflect (bounce) velocity.y by
/// `restitution`. Expressed with `Lt` + `Select`, so the contact decision lives
/// in EIR, not host code.
pub struct GroundContactSystem {
    pub restitution: f64,
}
impl EirSystem for GroundContactSystem {
    fn name(&self) -> &'static str {
        "physics.ground_contact"
    }
    fn lower_entity(&self, entity: u128, out: &mut Vec<Instruction>) {
        let mut next = out.iter().map(|i| i.result_id).max().unwrap_or(0) + 1;
        // cond = pos.y < 0
        out.push(instr(
            Opcode::ReadView,
            next,
            Some(ValueType::F64),
            vec![],
            None,
            Some(cr(entity, transform_id(), field::POS_Y)),
        ));
        let pos_id = next;
        next += 1;
        out.push(instr(
            Opcode::Const,
            next,
            Some(ValueType::F64),
            vec![],
            Some(crate::eir::Immediate::F64(0.0)),
            None,
        ));
        let zero_id = next;
        next += 1;
        out.push(instr(
            Opcode::Lt,
            next,
            Some(ValueType::Bool),
            vec![pos_id, zero_id],
            None,
            None,
        ));
        let below = next;
        next += 1;

        // new_vel = cond ? (-restitution * vel.y) : vel.y
        out.push(instr(
            Opcode::ReadView,
            next,
            Some(ValueType::F64),
            vec![],
            None,
            Some(cr(entity, velocity_id(), field::VEL_Y)),
        ));
        let vel_id = next;
        next += 1;
        out.push(instr(
            Opcode::Const,
            next,
            Some(ValueType::F64),
            vec![],
            Some(crate::eir::Immediate::F64(-self.restitution)),
            None,
        ));
        let neg_e = next;
        next += 1;
        out.push(instr(
            Opcode::Mul,
            next,
            Some(ValueType::F64),
            vec![neg_e, vel_id],
            None,
            None,
        ));
        let bounced = next;
        next += 1;
        out.push(instr(
            Opcode::Select,
            next,
            Some(ValueType::F64),
            vec![below, bounced, vel_id],
            None,
            None,
        ));
        let new_vel = next;
        next += 1;
        out.push(instr(
            Opcode::WriteView,
            0,
            None,
            vec![new_vel],
            None,
            Some(cr(entity, velocity_id(), field::VEL_Y)),
        ));

        // new_pos = cond ? 0 : pos.y
        out.push(instr(
            Opcode::Select,
            next,
            Some(ValueType::F64),
            vec![below, zero_id, pos_id],
            None,
            None,
        ));
        let new_pos = next;
        out.push(instr(
            Opcode::WriteView,
            0,
            None,
            vec![new_pos],
            None,
            Some(cr(entity, transform_id(), field::POS_Y)),
        ));
        out.push(instr(Opcode::Return, 0, None, vec![], None, None));
    }
}

/// A bounded walled domain (RFC-0008 contact stage): keeps every dynamic body
/// inside a box `|x| ≤ x`, `|z| ≤ z` (and optionally `y ≥ y_min`). On hitting a
/// wall the offending velocity component is reflected by `restitution` and the
/// position is clamped to the wall — i.e. the body's response is adjusted by the
/// impact (impulse ∝ approach velocity, scaled by restitution). Lowered to EIR
/// with comparisons + `Select`, so the contact decision lives in EIR.
pub struct WallSystem {
    pub x: f64,
    pub z: f64,
    pub y_min: f64,
    pub restitution: f64,
}
impl EirSystem for WallSystem {
    fn name(&self) -> &'static str {
        "physics.wall"
    }
    fn lower_entity(&self, entity: u128, out: &mut Vec<Instruction>) {
        let mut next = out.iter().map(|i| i.result_id).max().unwrap_or(0) + 1;
        for (pos_off, vel_off, limit) in [
            (field::POS_X, field::VEL_X, self.x),
            (field::POS_Z, field::VEL_Z, self.z),
        ] {
            let px = read_wall(out, &mut next, entity, transform_id(), pos_off);
            let vx = read_wall(out, &mut next, entity, velocity_id(), vel_off);
            let lo = const_wall(out, &mut next, -limit);
            let hi = const_wall(out, &mut next, limit);
            let hit_r = cmp_wall(out, &mut next, Opcode::Gt, px, hi);
            let hit_l = cmp_wall(out, &mut next, Opcode::Lt, px, lo);
            let one = const_wall(out, &mut next, 1.0);
            let zero = const_wall(out, &mut next, 0.0);
            let hr = sel_wall(out, &mut next, hit_r, one, zero);
            let hl = sel_wall(out, &mut next, hit_l, one, zero);
            let any = add_wall(out, &mut next, hr, hl);
            let half = const_wall(out, &mut next, 0.5);
            let hit = cmp_wall(out, &mut next, Opcode::Gt, any, half);
            let neg = const_wall(out, &mut next, -self.restitution);
            let reflected = mul_wall(out, &mut next, vx, neg);
            let new_v = sel_wall(out, &mut next, hit, reflected, vx);
            let inner = sel_wall(out, &mut next, hit_l, lo, px);
            let new_p = sel_wall(out, &mut next, hit_r, hi, inner);
            write_wall(out, entity, transform_id(), pos_off, new_p);
            write_wall(out, entity, velocity_id(), vel_off, new_v);
        }
        if self.y_min.is_finite() {
            let py = read_wall(out, &mut next, entity, transform_id(), field::POS_Y);
            let vy = read_wall(out, &mut next, entity, velocity_id(), field::VEL_Y);
            let lo = const_wall(out, &mut next, self.y_min);
            let hit = cmp_wall(out, &mut next, Opcode::Lt, py, lo);
            let neg = const_wall(out, &mut next, -self.restitution);
            let reflected = mul_wall(out, &mut next, vy, neg);
            let new_v = sel_wall(out, &mut next, hit, reflected, vy);
            let new_p = sel_wall(out, &mut next, hit, lo, py);
            write_wall(out, entity, transform_id(), field::POS_Y, new_p);
            write_wall(out, entity, velocity_id(), field::VEL_Y, new_v);
        }
        out.push(instr(Opcode::Return, 0, None, vec![], None, None));
    }
}

fn read_wall(
    out: &mut Vec<Instruction>,
    next: &mut u32,
    e: u128,
    comp: ComponentTypeId,
    off: u32,
) -> u32 {
    let r = *next;
    *next += 1;
    out.push(instr(
        Opcode::ReadView,
        r,
        Some(ValueType::F64),
        vec![],
        None,
        Some(cr(e, comp, off)),
    ));
    r
}
fn write_wall(out: &mut Vec<Instruction>, e: u128, comp: ComponentTypeId, off: u32, v: u32) {
    out.push(instr(
        Opcode::WriteView,
        0,
        None,
        vec![v],
        None,
        Some(cr(e, comp, off)),
    ));
}
fn const_wall(out: &mut Vec<Instruction>, next: &mut u32, v: f64) -> u32 {
    let r = *next;
    *next += 1;
    out.push(instr(
        Opcode::Const,
        r,
        Some(ValueType::F64),
        vec![],
        Some(crate::eir::Immediate::F64(v)),
        None,
    ));
    r
}
fn cmp_wall(out: &mut Vec<Instruction>, next: &mut u32, op: Opcode, a: u32, b: u32) -> u32 {
    let r = *next;
    *next += 1;
    out.push(instr(op, r, Some(ValueType::Bool), vec![a, b], None, None));
    r
}
fn sel_wall(out: &mut Vec<Instruction>, next: &mut u32, cond: u32, a: u32, b: u32) -> u32 {
    let r = *next;
    *next += 1;
    out.push(instr(
        Opcode::Select,
        r,
        Some(ValueType::F64),
        vec![cond, a, b],
        None,
        None,
    ));
    r
}
fn add_wall(out: &mut Vec<Instruction>, next: &mut u32, a: u32, b: u32) -> u32 {
    let r = *next;
    *next += 1;
    out.push(instr(
        Opcode::Add,
        r,
        Some(ValueType::F64),
        vec![a, b],
        None,
        None,
    ));
    r
}
fn mul_wall(out: &mut Vec<Instruction>, next: &mut u32, a: u32, b: u32) -> u32 {
    let r = *next;
    *next += 1;
    out.push(instr(
        Opcode::Mul,
        r,
        Some(ValueType::F64),
        vec![a, b],
        None,
        None,
    ));
    r
}

pub(crate) fn instr(
    opcode: Opcode,
    result_id: u32,
    result_type: Option<ValueType>,
    operands: Vec<u32>,
    constant: Option<crate::eir::Immediate>,
    target: Option<ComponentRef>,
) -> Instruction {
    Instruction {
        opcode,
        result_id,
        result_type,
        operands,
        constant,
        target,
    }
}

pub(crate) fn cr(entity: u128, component: ComponentTypeId, offset: u32) -> ComponentRef {
    ComponentRef {
        entity,
        component,
        offset,
    }
}

/// A composed set of reusable EIR systems run in declaration order each step.
pub struct PhysicsProgram {
    pub systems: Vec<Box<dyn EirSystem>>,
    pub entities: Vec<u128>,
    pub module: EirModule,
}

impl PhysicsProgram {
    /// Lower every system × every entity into one EIR module (deterministic
    /// ordering: system order, then entity id order).
    pub fn build(systems: Vec<Box<dyn EirSystem>>, entities: Vec<u128>) -> Self {
        Self::build_with_guards(systems, entities, &std::collections::BTreeSet::new())
    }

    /// RFC-0038: like `build`, but prepends the `active` guard to each pool
    /// slot's function (except systems that opt out).
    pub fn build_with_guards(
        systems: Vec<Box<dyn EirSystem>>,
        entities: Vec<u128>,
        guard_slots: &std::collections::BTreeSet<u128>,
    ) -> Self {
        let mut functions = Vec::new();
        let mut fid = 1u64;
        for sys in &systems {
            let mut ents = entities.clone();
            ents.sort_unstable();
            // The first function emitted for this system carries a `Barrier`,
            // which commits the previous systems' writes before any entity of
            // this system reads cross-entity state (start-of-system snapshot).
            let mut barrier_emitted = false;
            for entity in ents {
                let mut instrs = Vec::new();
                sys.lower_entity(entity, &mut instrs);
                // Skip systems that intentionally target no instruction at this
                // entity (e.g. a sensor only emits for its own entity).
                if !instrs.iter().any(|i| i.opcode == Opcode::Return) {
                    continue;
                }
                // RFC-0038: pool slots skip their body until activated.
                if guard_slots.contains(&entity) && sys.guards_pool_slots() {
                    prepend_active_guard(entity, &mut instrs);
                }
                let barrier = !barrier_emitted;
                barrier_emitted = true;
                // Namespace per-call-site history keys by the function id, so
                // the runtime's global history maps cannot alias the first
                // history site of one system×entity function onto another's
                // (issue #94). The low 32 bits stay the lowering-time site
                // (which distinguishes operators within a function); the
                // function id rides in the high 32 bits.
                namespace_history_sites(&mut instrs, fid);
                functions.push(Function {
                    id: fid,
                    effect_mask: crate::eir::EIR_EFFECT_READ_WORLD
                        | crate::eir::EIR_EFFECT_WRITE_WORLD
                        | if barrier {
                            crate::eir::EIR_EFFECT_BARRIER
                        } else {
                            0
                        },
                    argument_count: 0,
                    instructions: instrs,
                });
                fid += 1;
            }
        }
        let module = EirModule {
            module_hash: Hash256([0; 32]),
            schema_set_hash: Hash256([0; 32]),
            domain_ir_hash: Hash256([0; 32]),
            target_kind: 0,
            functions,
        };
        PhysicsProgram {
            systems,
            entities,
            module,
        }
    }
}

/// Rewrites every history-carrying instruction (`HistRead`/`HistWrite`/
/// `HistHas`/`LastCross` and the `CrossDown`/`RiseEdge`/`FallEdge` edges) in
/// a lowered function so its site constant is `(function_id << 32) | site`,
/// with the per-function site in the low 32 bits and the function id high.
///
/// Sites are allocated per function at lowering time; without the high bits the
/// runtime's global history maps would alias the first history site of every
/// function (issue #94). Deterministic: it depends only on the function id.
fn namespace_history_sites(instrs: &mut [Instruction], function_id: u64) {
    use crate::eir::Immediate;
    for ins in instrs.iter_mut() {
        if !matches!(
            ins.opcode,
            Opcode::HistRead
                | Opcode::HistWrite
                | Opcode::HistHas
                | Opcode::LastCross
                | Opcode::CrossDown
                | Opcode::RiseEdge
                | Opcode::FallEdge
        ) {
            continue;
        }
        if let Some(Immediate::U64(site)) = ins.constant {
            ins.constant = Some(Immediate::U64((function_id << 32) | (site & 0xffff_ffff)));
        }
    }
}

/// Applies ordered writes back to a scene, decoding f64 fields.
pub fn apply_writes(scene: &mut Scene, writes: &[crate::eir::WorldWrite]) -> Result<()> {
    // Canonical field component id -> field name, for grid cell writes.
    let field_names: std::collections::BTreeMap<ComponentTypeId, String> = scene
        .fields
        .keys()
        .map(|n| (field_component_id(n), n.clone()))
        .collect();
    for w in writes {
        if let Some(name) = field_names.get(&w.component) {
            // A grid field cell write: the field is not an entity; the
            // linear index rides in the offset.
            if let Some(f) = scene.fields.get_mut(name) {
                let idx = (w.offset / field::STATE_SLOT_BYTES) as usize;
                if idx >= f.cells().len() {
                    return Err(pwe_api::Error {
                        status: pwe_api::Status::Invalid,
                        detail: 7,
                        byte_offset: 0,
                    });
                }
                f.set_linear(idx, f64::from_bits(w.value));
            }
            continue;
        }
        let entity = pwe_api::EntityId(w.entity);
        let e = scene.get_mut(entity).ok_or(pwe_api::Error {
            status: pwe_api::Status::HandleStale,
            detail: 5,
            byte_offset: 0,
        })?;
        let value = f64::from_bits(w.value);
        if w.component == velocity_id() {
            let v = e.velocity.get_or_insert_with(Velocity::default);
            match w.offset {
                field::VEL_X => v.linear.x = value,
                field::VEL_Y => v.linear.y = value,
                field::VEL_Z => v.linear.z = value,
                _ => {}
            }
        } else if w.component == transform_id() {
            let t = e.transform.get_or_insert_with(Transform::default);
            match w.offset {
                field::POS_X => t.position.x = value,
                field::POS_Y => t.position.y = value,
                field::POS_Z => t.position.z = value,
                _ => {}
            }
        } else if w.component == state_id() {
            let st = e.state.get_or_insert_with(|| {
                crate::components::State::new(vec![0.0; crate::components::State::MAX_STATE_SLOTS])
            });
            let slot = (w.offset / field::STATE_SLOT_BYTES) as usize;
            if let Some(v) = st.values.get_mut(slot) {
                *v = value;
            }
        } else if w.component == active_id() {
            e.active = value != 0.0;
        }
    }
    Ok(())
}

/// A high-level simulation driven entirely by EIR: the physics system is
/// lowered once to an `EirModule`, and every step is executed through the
/// interpreter (RFC-0004: interpreter is the semantic oracle). The host only
/// supplies a `Scene` and applies the interpreter's ordered writes.
pub struct EirSimulation {
    pub scene: Scene,
    pub dt: f64,
    pub clock: u64,
    lowered: LoweredPhysics,
}

impl EirSimulation {
    pub fn new(scene: Scene, dt: f64) -> Self {
        let entities: Vec<u128> = scene
            .iter()
            .filter(|(_, e)| e.rigid_body.map(|rb| rb.is_dynamic != 0).unwrap_or(false))
            .map(|(id, _)| id.0)
            .collect();
        let lowered = lower_physics(&entities, scene.gravity.y, dt);
        Self {
            scene,
            dt,
            clock: 0,
            lowered,
        }
    }

    /// Advances one step purely through EIR.
    pub fn step(&mut self) -> Result<()> {
        let mut rt = SceneRuntime::new(&self.scene);
        // RFC-0049: stamp the time context the way every production step path
        // does. Leaving the `SceneRuntime` default (`step_dt = 0.0`) made
        // `step_dt()` report 0 and any program dividing by it trip the
        // deterministic division guard.
        rt.set_time_context(1.0, self.dt);
        let writes = self.lowered.module.interpret_with(
            &mut rt,
            pwe_api::WorldId(0),
            pwe_api::WorldVersion(0),
        )?;
        apply_writes(&mut self.scene, &writes)?;
        self.clock += 1;
        Ok(())
    }

    pub fn step_n(&mut self, n: u64) -> Result<()> {
        for _ in 0..n {
            self.step()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::RigidBody;
    use crate::math::Vec3;
    use crate::scene::Entity;
    use pwe_api::EntityId;

    #[test]
    fn pool_find_free_slot_scans_and_sees_pending() {
        let mut scene = Scene::new(Vec3::new(0.0, 0.0, 0.0));
        for id in 1..=3u128 {
            scene.insert(EntityId(id), Entity::dynamic());
        }
        scene.get_mut(EntityId(2)).unwrap().active = false;
        scene.get_mut(EntityId(3)).unwrap().active = false;
        assert_eq!(SceneRuntime::new(&scene).free_slot_scan(1, 3), 2.0);
        // A pending `active` write this step hides the slot from a second spawn.
        let mut rt = SceneRuntime::new(&scene);
        rt.write_field(cr(2, active_id(), 0), 1.0f64.to_bits());
        assert_eq!(rt.free_slot_scan(1, 3), 3.0);
        // `apply_writes` commits the flag.
        apply_writes(
            &mut scene,
            &[crate::eir::WorldWrite {
                entity: 2,
                component: active_id(),
                offset: 0,
                value: 1.0f64.to_bits(),
            }],
        )
        .unwrap();
        assert!(scene.get(EntityId(2)).unwrap().active);
        // A full pool yields 0.
        for id in 1..=3u128 {
            scene.get_mut(EntityId(id)).unwrap().active = true;
        }
        assert_eq!(SceneRuntime::new(&scene).free_slot_scan(1, 3), 0.0);
    }

    #[test]
    fn inactive_entities_are_not_presented() {
        let mut scene = Scene::new(Vec3::new(0.0, 0.0, 0.0));
        scene.insert(EntityId(1), Entity::dynamic());
        let mut hidden = Entity::dynamic();
        hidden.active = false;
        scene.insert(EntityId(2), hidden);
        let frame = crate::present::snapshot_with(&Default::default(), &[], &scene, None);
        assert_eq!(frame.entities.len(), 1);
    }

    #[test]
    fn composed_program_gravity_integrate_damping_is_deterministic_and_valid() {
        // Compose gravity + integrate + damping and run against a scene.
        let mut scene = Scene::new(Vec3::new(0.0, -9.81, 0.0));
        body(&mut scene, 1, 10.0, 0.0, true);
        body(&mut scene, 2, 20.0, 0.0, true);

        let entities: Vec<u128> = vec![1, 2];
        let program = PhysicsProgram::build(
            vec![
                Box::new(GravitySystem {
                    gravity_y: -9.81,
                    dt: 1.0 / 60.0,
                }),
                Box::new(IntegrateSystem { dt: 1.0 / 60.0 }),
                Box::new(DampingSystem { factor: 0.995 }),
            ],
            entities,
        );

        // Module validates (SSA/type/terminator).
        program.module.validate(true).unwrap();

        // Two identical runs must yield identical positions.
        let run = |scene: &mut Scene| -> f64 {
            let mut rt = SceneRuntime::new(scene);
            let writes = program
                .module
                .interpret_with(&mut rt, pwe_api::WorldId(0), pwe_api::WorldVersion(0))
                .unwrap();
            apply_writes(scene, &writes).unwrap();
            scene.position(EntityId(1)).unwrap().y
        };
        let mut s1 = scene.clone();
        let mut s2 = scene.clone();
        let a = run(&mut s1);
        let b = run(&mut s2);
        assert_eq!(a, b);
        // Gravity acts: body 1 fell.
        assert!(a < 10.0, "body fell to {a}");
    }

    #[test]
    fn composed_program_with_ground_contact_clamps_and_bounces() {
        // Gravity + integrate + ground contact: a body dropped from height with
        // restitution must land, not tunnel below y=0.
        let mut scene = Scene::new(Vec3::new(0.0, -9.81, 0.0));
        body(&mut scene, 1, 5.0, 0.0, true);

        let program = PhysicsProgram::build(
            vec![
                Box::new(GravitySystem {
                    gravity_y: -9.81,
                    dt: 1.0 / 60.0,
                }),
                Box::new(IntegrateSystem { dt: 1.0 / 60.0 }),
                Box::new(GroundContactSystem { restitution: 0.6 }),
            ],
            vec![1],
        );
        program.module.validate(true).unwrap();

        let mut min_y = f64::INFINITY;
        let mut bounced_above = false;
        let mut below = false;
        for _ in 0..240 {
            let mut rt = SceneRuntime::new(&scene);
            let writes = program
                .module
                .interpret_with(&mut rt, pwe_api::WorldId(0), pwe_api::WorldVersion(0))
                .unwrap();
            apply_writes(&mut scene, &writes).unwrap();
            let y = scene.position(EntityId(1)).unwrap().y;
            min_y = min_y.min(y);
            // Once we've contacted the ground (pos dropped near 0) and later
            // rise above it, we observed a bounce.
            if y <= 1e-6 {
                below = true;
            }
            if below && y > 0.01 {
                bounced_above = true;
            }
        }
        // Must never go below the ground plane.
        assert!(min_y >= -1e-9, "body tunneled to {min_y}");
        // The body must have contacted the ground and then bounced above it.
        assert!(bounced_above, "expected a bounce, min_y={min_y}");
    }

    fn body(scene: &mut Scene, id: u128, y: f64, vy: f64, dynamic: bool) {
        let mut e = Entity::dynamic();
        e.transform = Some(Transform {
            position: Vec3::new(0.0, y, 0.0),
            ..Default::default()
        });
        e.velocity = Some(Velocity {
            linear: Vec3::new(0.0, vy, 0.0),
            angular: Vec3::ZERO,
        });
        e.rigid_body = Some(RigidBody {
            mass: 1.0,
            restitution: 0.0,
            friction: 0.0,
            is_dynamic: dynamic as u8,
        });
        scene.insert(EntityId(id), e);
    }

    #[test]
    fn eir_simulation_matches_analytic_free_fall() {
        // Semi-implicit Euler: v_{n+1} = v_n + g*dt; y_{n+1} = y_n + v_{n+1}*dt.
        // Closed form after n steps: y = y0 + v0*t + 0.5*g*t*t + 0.5*g*dt*t.
        let g = -9.81;
        let dt = 1.0 / 60.0;
        let mut scene = Scene::new(Vec3::new(0.0, g, 0.0));
        body(&mut scene, 1, 10.0, 2.0, true);
        let mut eir = EirSimulation::new(scene, dt);

        let n = 120u64;
        eir.step_n(n).unwrap();
        let t = n as f64 * dt;
        let expected = 10.0 + 2.0 * t + 0.5 * g * t * t + 0.5 * g * dt * t;
        let actual = eir.scene.position(EntityId(1)).unwrap().y;
        assert!(
            (actual - expected).abs() < 1e-6,
            "eir={actual} expected={expected}"
        );
    }

    #[test]
    fn lower_and_run_gravity_integration() {
        let mut scene = Scene::new(Vec3::new(0.0, -9.81, 0.0));
        body(&mut scene, 1, 10.0, 0.0, true);
        let dt = 1.0 / 60.0;

        let lowered = lower_physics(&[1u128], scene.gravity.y, dt);
        let mut rt = SceneRuntime::new(&scene);
        let writes = lowered
            .module
            .interpret_with(&mut rt, pwe_api::WorldId(0), pwe_api::WorldVersion(0))
            .unwrap();
        assert!(!writes.is_empty());

        // Apply writes: velocity.y should become -9.81*dt; position.y should drop by that.
        let vy0 = scene.get(EntityId(1)).unwrap().velocity.unwrap().linear.y;
        let y0 = scene
            .get(EntityId(1))
            .unwrap()
            .transform
            .unwrap()
            .position
            .y;
        apply_writes(&mut scene, &writes).unwrap();
        let vy1 = scene.get(EntityId(1)).unwrap().velocity.unwrap().linear.y;
        let y1 = scene
            .get(EntityId(1))
            .unwrap()
            .transform
            .unwrap()
            .position
            .y;
        assert!((vy1 - (vy0 + scene.gravity.y * dt)).abs() < 1e-9);
        assert!((y1 - (y0 + vy1 * dt)).abs() < 1e-9);
    }
}
