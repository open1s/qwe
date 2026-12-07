//! Cross-backend runtime: compile a program once, then step it with the
//! interpreter and the CPU JIT, requiring byte-identical writes each step.
use super::*;

// ---------------------------------------------------------------------------
// Cross-backend runtime
// ---------------------------------------------------------------------------

/// A declared `conserved { expr; tolerance }` quantity and its tracked drift.
struct ConservedSpec {
    expr: String,
    tolerance: f64,
    first: Option<f64>,
    last: f64,
}

/// Runs a compiled program's low-level IR across the interpreter and the CPU
/// JIT, verifying they produce byte-identical writes (the "run cross" contract).
/// A prepared neighbourhood bond net: (ids, min, max, axis, angle).
type BondNetSpec = (
    Vec<u128>,
    Vec<u128>,
    bool, // self-net (`other` omitted): emit each unordered pair once
    f64,
    f64,
    Option<(f64, f64, f64)>,
    Option<f64>,
);

pub struct LangRuntime {
    pub scene: Scene,
    pub program: PhysicsProgram,
    pub module: EirModule,
    /// Cached execution order / call index for `optimized` (built once).
    call_index: crate::eir::CallIndex,
    /// Phase-3 optimizing tier: the same program after constant folding and
    /// `Mul`/`Add` -> `Fma` fusion. `step_interpreter` executes this form; the
    /// `jit` backend keeps the unoptimized EIR, so `step_cross` differentially
    /// verifies the optimizer against the generic semantics.
    pub(crate) optimized: EirModule,
    pub clock: u64,
    /// Seconds advanced per step (the `update` system's dt, else 1/60).
    pub sim_dt: f64,
    /// This runtime's region id (for cross-runtime channel routing).
    pub region: pwe_api::RegionId,
    jit: CpuJit,
    jit_key: CodeCacheKey,
    /// Cross-runtime channel router backing the language `chan`s.
    router: crate::channel::ChannelRouter,
    /// The scene entity ids that are channels (their `state[0]` is the value).
    channel_ids: Vec<u128>,
    /// Entity id -> name, for presentation labels.
    entity_names: std::collections::BTreeMap<u128, String>,
    /// Field names that are solver-internal (`wave`'s `prev` time-shift buffer)
    /// and are not presented as physical fields.
    hidden_fields: std::collections::BTreeSet<String>,
    /// Render bonds: RFC-0040 soft-body edges plus declared `bond a b`
    /// (molecules). Drawn ball-and-stick, with order/polarity/cloud.
    bonds: Vec<crate::present::Bond>,
    /// Neighbourhood bond nets: (tagged entity ids, min, max, axis, angle).
    /// Recomputed each frame so bonds form/break by proximity.
    bond_nets: Vec<BondNetSpec>,
    /// Optional peer region: when set, `send` also routes to the peer's channel.
    peer_region: Option<pwe_api::RegionId>,
    /// Execution context for `time`/`random`/`emit` (seeded → reproducible).
    env: crate::eir::ExecEnv,
    /// Raw invariant expressions in source order; verdict field `i` of the
    /// hidden check component belongs to `invariant_exprs[i]` (diagnostics).
    invariant_exprs: Vec<String>,
    /// Reaction budgets (`events`) of each `gillespie` system in source order;
    /// verdict field `i` of the hidden budget component belongs to
    /// `gillespie_events[i]` (diagnostics).
    gillespie_events: Vec<u32>,
    /// When set, every step asserts that no entity state became non-finite and
    /// fails with detail 88 otherwise (catches unphysical blow-ups).
    finite_check: bool,
    /// Declared conserved quantities (drift tracked over the run; detail 87).
    conserved: Vec<ConservedSpec>,
    /// Optional Metal GPU context (`pwe run --gpu`); field sweeps run on the GPU.
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    gpu: Option<crate::gpu::Gpu>,
    /// Use the opt-in threaded-dispatch interpreter (else the jump table).
    threaded: bool,
    /// Register files recycled across steps, so a steady-state step neither
    /// allocates nor zeroes a call frame.
    frames: crate::eir::FramePool,
}

impl LangRuntime {
    /// Enables hotness-based promotion to the native JIT backend (opt-in;
    /// verifies byte-identical to the interpreter via `step_cross`).
    pub fn enable_native_jit(&mut self, on: bool) {
        self.jit.set_native_jit(on);
    }

    /// Number of steps the native JIT backend executed.
    pub fn native_executions(&self) -> u64 {
        self.jit.native_executions()
    }

    /// Enables the opt-in **threaded-dispatch** interpreter (default: off). The
    /// jump-table interpreter stays the faster default; this is selectable and
    /// differentially verified. Supported only for modules whose opcodes are all
    /// in the threaded subset; other modules fall back to the jump table.
    pub fn enable_threaded_dispatch(&mut self, on: bool) {
        self.threaded = on;
    }

    /// Enables/disables the Metal GPU backend for field sweeps. Available only
    /// in a `--features gpu` build on macOS; other builds return an error when
    /// asked to enable it. The GPU computes in f32, so this is an **approximate**
    /// accelerator (the CPU path stays deterministic).
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    pub fn enable_gpu(&mut self, on: bool) -> Result<()> {
        if on {
            let gpu = crate::gpu::Gpu::new()?;
            self.gpu = Some(gpu);
        } else {
            self.gpu = None;
        }
        Ok(())
    }

    /// See the `gpu` build; this build has no GPU backend.
    #[cfg(not(all(feature = "gpu", target_os = "macos")))]
    pub fn enable_gpu(&mut self, on: bool) -> Result<()> {
        if on {
            return Err(pwe_api::Error {
                status: pwe_api::Status::Invalid,
                detail: 97,
                byte_offset: 0,
            });
        }
        Ok(())
    }

    /// Compiles source and boots a runtime with an executable scene.
    ///
    /// `import` directives resolve relative to the current directory; see
    /// [`LangRuntime::compile_with_base`] for an explicit base (#92).
    pub fn compile(source: &str) -> Result<Self> {
        let compiled = compile(source)?;
        let scene = compiled.parsed.model.build_scene();
        Self::from_compiled_region(compiled, scene, RegionId(1))
    }

    /// Like [`LangRuntime::compile`], resolving `import` directives relative to
    /// `base_dir` (the doctest/REPL text path has no source file of its own).
    pub fn compile_with_base(source: &str, base_dir: &std::path::Path) -> Result<Self> {
        let compiled = compile_with_base(source, base_dir)?;
        let scene = compiled.parsed.model.build_scene();
        Self::from_compiled_region(compiled, scene, RegionId(1))
    }

    /// Compiles a program file with its `import` fragments resolved.
    pub fn compile_file(path: &std::path::Path) -> Result<Self> {
        let compiled = compile_file(path)?;
        let scene = compiled.parsed.model.build_scene();
        Self::from_compiled_region(compiled, scene, RegionId(1))
    }

    /// Compiles source into a runtime belonging to `region` (for cross-runtime
    /// channel routing).
    pub fn compile_in_region(source: &str, region: RegionId) -> Result<Self> {
        let compiled = compile(source)?;
        let scene = compiled.parsed.model.build_scene();
        Self::from_compiled_region(compiled, scene, region)
    }

    /// Boots a runtime from an already-compiled program and a scene.
    pub fn from_compiled(compiled: CompiledProgram, scene: Scene) -> Result<Self> {
        Self::from_compiled_region(compiled, scene, RegionId(1))
    }

    /// Boots a runtime from a compiled program, scene, and owning region.
    pub fn from_compiled_region(
        compiled: CompiledProgram,
        scene: Scene,
        region: RegionId,
    ) -> Result<Self> {
        let module = compiled.eir.clone();
        let program = compiled.program;
        // The simulation clock advances by the integrating system's dt so `t`
        // tracks integration time: an `update` system first, then a
        // `gillespie` reaction window, then any other system that declares a
        // `dt` (`rk4`, `nbody`, `pair`, `drift`, `wave`, …). Without that last
        // clause an rk4-only program fell back to 1/60 while the state
        // integrated at its declared `dt`, so the clock and the model disagreed
        // by a factor of dt·60. Fall back to 1/60 when nothing declares one.
        let sim_dt = compiled
            .parsed
            .systems
            .iter()
            .find(|s| s.kind == "update")
            .or_else(|| {
                compiled
                    .parsed
                    .systems
                    .iter()
                    .find(|s| s.kind == "gillespie")
            })
            .or_else(|| {
                compiled
                    .parsed
                    .systems
                    .iter()
                    .find(|s| s.params.contains_key("dt"))
            })
            .and_then(|s| s.params.get("dt").copied())
            .unwrap_or(1.0 / 60.0);

        // Prepare a CPU JIT over the same low-level IR.
        let mut jit = CpuJit::new();
        jit.require_manifest(Hash256([7; 32]));
        jit.set_grants(Access::WRITE);
        let profile = profile_hash(b"pwe-lang");
        let code = jit.compile(&module, 0, profile, vec![JitAssumption::World(WorldId(0))])?;
        jit.publish(code)?;
        let jit_key = CodeCacheKey {
            module_hash: module.module_hash,
            target: 0,
            profile,
        };

        // Build the cross-runtime channel bridge: one router entry per language `chan`.
        let body_count = compiled.parsed.model.entities.len() as u128;
        let channel_ids: Vec<u128> = compiled
            .parsed
            .model
            .channels
            .iter()
            .enumerate()
            .map(|(i, _)| body_count + (i as u128) + 1)
            .collect();
        let mut entity_names: std::collections::BTreeMap<u128, String> = compiled
            .parsed
            .model
            .entities
            .iter()
            .enumerate()
            .map(|(i, e)| ((i as u128) + 1, e.name.clone()))
            .collect();
        for (i, c) in compiled.parsed.model.channels.iter().enumerate() {
            entity_names.insert(body_count + (i as u128) + 1, c.name.clone());
        }
        // RFC-0038: pool slots are named `<pool>#<k>`.
        for (name, base, count) in compiled.parsed.model.pool_ranges() {
            for k in 0..count {
                entity_names.insert(base + k as u128, format!("{name}#{k}"));
            }
        }
        // RFC-0040: soft particles are `<body>#<k>`.
        for (name, base, nx, ny, nz, _) in compiled.parsed.model.soft_ranges() {
            for k in 0..(nx * ny * nz) {
                entity_names.insert(base + k as u128, format!("{name}#{k}"));
            }
        }
        let mut router = ChannelRouter::new(region);
        for &cid in &channel_ids {
            router.channel(ChannelAddr::new(region, ChannelId(cid as u64)), 1);
        }

        // `wave`'s `prev` field is an internal time-shift buffer, not a
        // physical quantity — keep it out of the 3D view.
        let hidden_fields: std::collections::BTreeSet<String> = compiled
            .parsed
            .systems
            .iter()
            .filter(|s| s.kind == "wave")
            .filter_map(|s| s.string_params.get("prev").cloned())
            .collect();
        let mut bonds: Vec<crate::present::Bond> = compiled
            .parsed
            .model
            .soft_bonds()
            .into_iter()
            .map(|(a, b)| crate::present::Bond::single(a, b))
            .collect();
        {
            let name_to_id: std::collections::BTreeMap<&String, u128> =
                entity_names.iter().map(|(id, n)| (n, *id)).collect();
            for bd in &compiled.parsed.model.bonds {
                if let (Some(&ia), Some(&ib)) = (name_to_id.get(&bd.a), name_to_id.get(&bd.b)) {
                    bonds.push(crate::present::Bond {
                        a: ia,
                        b: ib,
                        order: bd.order,
                        polarity: bd.polarity,
                        cloud: bd.cloud,
                        min: bd.min,
                        max: bd.max,
                    });
                }
            }
        }
        let bond_nets: Vec<BondNetSpec> = compiled
            .parsed
            .model
            .bond_nets
            .iter()
            .map(|net| {
                let pick = |t: &str| -> Vec<u128> {
                    compiled
                        .parsed
                        .model
                        .entities
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| e.tags.iter().any(|x| x == t))
                        .map(|(i, _)| (i as u128) + 1)
                        .collect()
                };
                let a = pick(&net.tag);
                let self_net = net.other.is_none();
                let b = net.other.as_deref().map(pick).unwrap_or_else(|| a.clone());
                (a, b, self_net, net.min, net.max, net.axis, net.angle)
            })
            .collect();
        let optimized = module.optimize();
        let call_index = optimized.prepare_index();
        Ok(Self {
            scene,
            program,
            module,
            call_index,
            optimized,
            clock: 0,
            sim_dt,
            hidden_fields,
            bonds,
            bond_nets,
            region,
            jit,
            jit_key,
            router,
            channel_ids,
            entity_names,
            peer_region: None,
            env: crate::eir::ExecEnv::default(),
            finite_check: false,
            #[cfg(all(feature = "gpu", target_os = "macos"))]
            gpu: None,
            threaded: false,
            frames: crate::eir::FramePool::default(),
            conserved: compiled
                .parsed
                .systems
                .iter()
                .filter(|s| s.kind == "conserved")
                .map(|s| ConservedSpec {
                    expr: s
                        .assigns
                        .get("expr")
                        .or_else(|| s.update.get("expr"))
                        .cloned()
                        .unwrap_or_default(),
                    tolerance: s.params.get("tolerance").copied().unwrap_or(1e-4),
                    first: None,
                    last: 0.0,
                })
                .collect(),
            invariant_exprs: compiled
                .parsed
                .systems
                .iter()
                .filter(|s| s.kind == "invariant")
                .filter_map(|s| {
                    s.assigns
                        .get("expr")
                        .or_else(|| s.update.get("expr"))
                        .cloned()
                })
                .collect(),
            gillespie_events: compiled
                .parsed
                .systems
                .iter()
                .filter(|s| s.kind == "gillespie")
                .map(|s| {
                    s.params
                        .get("events")
                        .copied()
                        .unwrap_or(GILLESPIE_DEFAULT_EVENTS as f64) as u32
                })
                .collect(),
        })
    }

    /// Configures the peer region; when set, `send` also routes the value to the
    /// peer's channel (which the peer can `ingest` and `recv`).
    pub fn set_peer(&mut self, peer: RegionId) {
        self.peer_region = Some(peer);
    }

    /// Events emitted by the language `emit(...)` during the most recent step,
    /// in deterministic order.
    pub fn emitted_events(&self) -> &[crate::eir::EmittedEvent] {
        &self.env.events
    }

    /// Values logged by the language `print(...)` during the most recent step,
    /// in execution order (a debugging side-channel).
    pub fn logs(&self) -> &[String] {
        &self.env.log
    }

    /// Drains and returns the values logged by `print(...)` since the last call.
    pub fn drain_logs(&mut self) -> Vec<String> {
        std::mem::take(&mut self.env.log)
    }

    /// Pushes every channel's current value to the peer region's outbox (the
    /// cross-runtime / network transport).
    fn publish_channels(&mut self) {
        let Some(peer) = self.peer_region else {
            return;
        };
        for &cid in &self.channel_ids {
            let value = self
                .scene
                .get(EntityId(cid))
                .and_then(|e| e.state.as_ref())
                .map(|s| s.values[0])
                .unwrap_or(0.0);
            let _ = self.router.send(
                ChannelAddr::new(peer, ChannelId(cid as u64)),
                &value.to_bits().to_le_bytes(),
            );
        }
    }

    /// Serializes this runtime's outbound channel messages (the wire transport).
    pub fn transport_out(&self) -> Result<Vec<u8>> {
        self.router.encode_outbox()
    }

    /// Ingests a wire document from a peer, writing delivered messages into this
    /// runtime's channel entities so `recv` observes them.
    pub fn ingest(&mut self, bytes: &[u8]) -> Result<usize> {
        let delivered = self.router.ingest(bytes)?;
        for &cid in &self.channel_ids {
            let addr = ChannelAddr::new(self.region, ChannelId(cid as u64));
            if let Some(msg) = self.router.recv(addr)? {
                if msg.len() == 8 {
                    let value = f64::from_bits(u64::from_le_bytes(
                        msg[..8].try_into().expect("length-checked slice"),
                    ));
                    if let Some(e) = self.scene.get_mut(EntityId(cid)) {
                        if let Some(st) = e.state.as_mut() {
                            st.values[0] = value;
                        }
                    }
                }
            }
        }
        Ok(delivered)
    }

    /// Exchanges channel messages with a peer runtime over the wire (both ways).
    pub fn exchange(&mut self, peer: &mut LangRuntime) -> Result<()> {
        let to_peer = self.router.encode_outbox()?;
        let to_self = peer.router.encode_outbox()?;
        self.ingest(&to_self)?;
        peer.ingest(&to_peer)?;
        Ok(())
    }

    /// A presentation frame for the 3D web viewer: bodies rendered as entities
    /// (position from transform or state), and declared channels reported as
    /// channel values.
    pub fn present_frame(
        &self,
        camera: Option<crate::present::CameraVisual>,
    ) -> crate::present::PresentationFrame {
        let mut frame = crate::present::snapshot_with(
            &self.entity_names,
            &self.channel_ids,
            &self.scene,
            camera,
        );
        if !self.hidden_fields.is_empty() {
            frame
                .fields
                .retain(|f| !self.hidden_fields.contains(&f.name));
        }
        if !self.bonds.is_empty() {
            frame.bonds = self.bonds.clone();
        }
        if !self.bond_nets.is_empty() {
            let pos: std::collections::BTreeMap<u128, (f64, f64, f64)> = frame
                .entities
                .iter()
                .map(|e| (e.id, (e.position.x, e.position.y, e.position.z)))
                .collect();
            for (ga, gb, self_net, min, max, axis, angle) in &self.bond_nets {
                for ia in ga {
                    for ib in gb {
                        if ia == ib || (*self_net && ia >= ib) {
                            continue;
                        }
                        if let (Some(&(ax, ay, az)), Some(&(bx, by, bz))) =
                            (pos.get(ia), pos.get(ib))
                        {
                            let ex = ax - bx;
                            let ey = ay - by;
                            let ez = az - bz;
                            let d = (ex * ex + ey * ey + ez * ez).sqrt();
                            // Bond-angle gate: the bond line must lie within
                            // `angle` of `axis` (|cos| >= cos(angle)).
                            let dir_ok = match (axis, angle) {
                                (Some((cx, cy, cz)), Some(a)) if d >= 1e-9 => {
                                    let al = (cx * cx + cy * cy + cz * cz).sqrt();
                                    if al < 1e-9 {
                                        true
                                    } else {
                                        ((ex * cx + ey * cy + ez * cz) / (d * al)).abs() >= a.cos()
                                    }
                                }
                                _ => true,
                            };
                            if dir_ok && d >= *min && d <= *max {
                                frame.bonds.push(crate::present::Bond {
                                    a: *ia,
                                    b: *ib,
                                    order: 1,
                                    polarity: 0.0,
                                    cloud: false,
                                    min: None,
                                    max: None,
                                });
                            }
                        }
                    }
                }
            }
        }
        frame
    }

    /// Resets the runtime to a previously captured scene (step 0, cleared
    /// execution context). Used by the live viewer's Restart. The RFC-0049 time
    /// scale is a playback setting, so it survives the reset.
    pub fn reset_to(&mut self, scene: Scene) {
        let scale = self.env.time_scale;
        self.scene = scene;
        self.clock = 0;
        self.env = crate::eir::ExecEnv::default();
        self.env.time_scale = scale;
    }

    /// Enables/disables the per-step non-finite state check (detail 88).
    pub fn set_finite_check(&mut self, on: bool) {
        self.finite_check = on;
    }

    /// Fails (detail 88) when any entity's state holds a non-finite value.
    pub fn assert_finite(&self) -> Result<()> {
        for (id, e) in &self.scene.entities {
            let id = id.0;
            if let Some(st) = &e.state {
                for (i, v) in st.values.iter().enumerate() {
                    if !v.is_finite() {
                        let name = self
                            .entity_names
                            .get(&id)
                            .cloned()
                            .unwrap_or_else(|| format!("#{id}"));
                        return Err(error_at(
                            Status::EirInvalid,
                            88,
                            0,
                            format!("entity `{name}` slot {i} is non-finite ({v})"),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Tracks each declared conserved quantity: the first value is the reference;
    /// each step's drift must stay within `tolerance` (detail 87).
    fn check_conserved(&mut self, writes: &[WorldWrite]) -> Result<()> {
        if self.conserved.is_empty() {
            return Ok(());
        }
        for w in writes {
            if w.component != crate::physics_eir::conserved_id() {
                continue;
            }
            let idx = (w.offset / crate::physics_eir::field::STATE_SLOT_BYTES) as usize;
            let Some(spec) = self.conserved.get_mut(idx) else {
                continue;
            };
            let v = f64::from_bits(w.value);
            match spec.first {
                None => {
                    spec.first = Some(v);
                    spec.last = v;
                }
                Some(first) => {
                    spec.last = v;
                    let drift = (v - first).abs();
                    let scale = first.abs().max(1.0);
                    if drift > spec.tolerance * scale {
                        return Err(error_at(
                            Status::EirInvalid,
                            87,
                            0,
                            format!(
                                "conserved quantity `{}` drifted: {first} -> {v} (Δ={drift}, tol={})",
                                spec.expr, spec.tolerance
                            ),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// `(expression, relative drift)` for each declared conserved quantity.
    pub fn conserved_drifts(&self) -> Vec<(String, f64)> {
        self.conserved
            .iter()
            .filter_map(|s| {
                let first = s.first?;
                let scale = first.abs().max(1.0);
                Some((s.expr.clone(), (s.last - first).abs() / scale))
            })
            .collect()
    }

    /// RFC-0049: the current time scale (`1.0` = unscaled).
    pub fn time_scale(&self) -> f64 {
        self.env.time_scale
    }

    /// RFC-0049: sets the time scale applied from the next step onward (the
    /// current step's `dt` is already fixed). Returns the **applied** scale: a
    /// finite, non-negative request is clamped to `[0, TIME_SCALE_MAX]`; a
    /// negative/NaN/infinite request leaves the scale unchanged. The language
    /// `set_time_scale` builtin shares this definition.
    pub fn set_time_scale(&mut self, requested: f64) -> f64 {
        self.env.set_time_scale(requested)
    }

    /// RFC-0049: the effective step length the **next** step will advance by
    /// (`sim_dt * time_scale`).
    pub fn effective_dt(&self) -> f64 {
        self.sim_dt * self.env.time_scale
    }

    /// Advances the global simulation clock by `dt` (the already-scaled step).
    fn advance_clock(&mut self, dt: f64) {
        self.scene.sim_time += dt;
        self.clock += 1;
        self.publish_channels();
    }

    /// Fails the step when any invariant verdict write is 1 — the invariant's
    /// expression evaluated to zero or NaN for some entity as the systems left
    /// the state. Verdict fields map back to their invariant expressions in
    /// source order for diagnostics.
    fn check_invariants(&self, writes: &[WorldWrite]) -> Result<()> {
        for w in writes {
            if w.component == crate::physics_eir::check_id() && f64::from_bits(w.value) >= 0.5 {
                let idx = (w.offset / crate::physics_eir::field::STATE_SLOT_BYTES) as usize;
                let desc = self
                    .invariant_exprs
                    .get(idx)
                    .map(String::as_str)
                    .unwrap_or("unknown");
                return Err(error_at(
                    Status::EirInvalid,
                    69,
                    0,
                    format!("invariant '{desc}' violated for entity {}", w.entity),
                ));
            }
        }
        Ok(())
    }

    /// Fails the step when a `gillespie` budget verdict is 1: the entity needed
    /// more reactions inside one step than its `events` budget allows, so the
    /// trajectory would have been silently truncated. Verdict fields map back to
    /// their system's budget in source order.
    fn check_gillespie_budget(&self, writes: &[WorldWrite]) -> Result<()> {
        for w in writes {
            if w.component == crate::physics_eir::gillespie_budget_id()
                && f64::from_bits(w.value) >= 0.5
            {
                let idx = (w.offset / crate::physics_eir::field::STATE_SLOT_BYTES) as usize;
                let events = self.gillespie_events.get(idx).copied().unwrap_or(0);
                return Err(error_at(
                    Status::EirInvalid,
                    106,
                    0,
                    format!(
                        "gillespie reaction budget exhausted for entity {}: more than \
`events = {events}` reactions were needed in one step; raise `events` or lower `dt`",
                        w.entity
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Interpreter backend step: run the EIR, apply the ordered writes.
    pub fn step_interpreter(&mut self) -> Result<Vec<WorldWrite>> {
        #[cfg(all(feature = "gpu", target_os = "macos"))]
        let mut rt = SceneRuntime::with_gpu(&self.scene, self.gpu.as_ref());
        #[cfg(not(all(feature = "gpu", target_os = "macos")))]
        let mut rt = SceneRuntime::new(&self.scene);
        // RFC-0049: the step's effective dt is fixed at entry from the current
        // time scale; a `set_time_scale` during the step applies to the next one.
        let dt = self.effective_dt();
        rt.set_time_context(self.env.time_scale, dt);
        self.env.time = self.scene.sim_time;
        self.env.step = self.clock;
        self.env.step_dt = dt;
        self.env.events.clear();
        crate::eir::drain_due_events(&mut self.env);
        // The module was validated once at compile; executing skips the
        // dominance re-check every step (vital for unrolled field solvers).
        let writes = if self.threaded && self.optimized.threaded_supported() {
            self.optimized
                .execute_threaded_with_index(&mut rt, &mut self.env, &self.call_index)?
        } else {
            self.optimized.execute_with_index(
                &mut rt,
                &mut self.env,
                &self.call_index,
                &mut self.frames,
            )?
        };
        self.check_invariants(&writes)?;
        self.check_gillespie_budget(&writes)?;
        let overlays = rt.take_overlays();
        apply_writes(&mut self.scene, &writes)?;
        crate::physics_eir::flush_overlays(&mut self.scene, &overlays);
        if self.finite_check {
            self.assert_finite()?;
        }
        self.check_conserved(&writes)?;
        self.advance_clock(dt);
        Ok(writes)
    }

    /// CPU JIT backend step over the same low-level IR.
    pub fn step_jit(&mut self) -> Result<Vec<WorldWrite>> {
        #[cfg(all(feature = "gpu", target_os = "macos"))]
        let mut rt = SceneRuntime::with_gpu(&self.scene, self.gpu.as_ref());
        #[cfg(not(all(feature = "gpu", target_os = "macos")))]
        let mut rt = SceneRuntime::new(&self.scene);
        let dt = self.effective_dt();
        rt.set_time_context(self.env.time_scale, dt);
        self.env.time = self.scene.sim_time;
        self.env.step = self.clock;
        self.env.step_dt = dt;
        self.env.events.clear();
        crate::eir::drain_due_events(&mut self.env);
        let writes = self.jit.execute_with_env_validated(
            &self.jit_key,
            &mut rt,
            &mut self.env,
            WorldId(0),
            WorldVersion(0),
        )?;
        self.check_invariants(&writes)?;
        self.check_gillespie_budget(&writes)?;
        let overlays = rt.take_overlays();
        apply_writes(&mut self.scene, &writes)?;
        crate::physics_eir::flush_overlays(&mut self.scene, &overlays);
        self.advance_clock(dt);
        Ok(writes)
    }

    /// Cross-backend step: run the interpreter and the JIT on identical scene
    /// clones against an identical seeded execution context and require
    /// byte-identical writes, then apply one authoritative result. This is the
    /// "run cross" guarantee — both backends share EIR semantics and must agree,
    /// including for `time`/`random`/`emit`.
    pub fn step_cross(&mut self) -> Result<Vec<WorldWrite>> {
        let a = self.scene.clone();
        let b = self.scene.clone();
        // RFC-0049: both backends share one effective dt, captured before either
        // runs, so a time-scale change made by one backend cannot desynchronize
        // them within a step.
        let dt = self.effective_dt();
        let scale = self.env.time_scale;
        let base = {
            let mut e = self.env.clone();
            e.time = self.scene.sim_time;
            e.step = self.clock;
            e.step_dt = dt;
            e.events.clear();
            crate::eir::drain_due_events(&mut e);
            e
        };

        let mut env_a = base.clone();
        #[cfg(all(feature = "gpu", target_os = "macos"))]
        let mut rt_a = SceneRuntime::with_gpu(&a, self.gpu.as_ref());
        #[cfg(not(all(feature = "gpu", target_os = "macos")))]
        let mut rt_a = SceneRuntime::new(&a);
        rt_a.set_time_context(scale, dt);
        let int_writes = if self.threaded && self.optimized.threaded_supported() {
            self.optimized
                .execute_threaded_with_index(&mut rt_a, &mut env_a, &self.call_index)?
        } else {
            self.optimized.execute_with_index(
                &mut rt_a,
                &mut env_a,
                &self.call_index,
                &mut self.frames,
            )?
        };

        let mut env_b = base.clone();
        #[cfg(all(feature = "gpu", target_os = "macos"))]
        let mut rt_b = SceneRuntime::with_gpu(&b, self.gpu.as_ref());
        #[cfg(not(all(feature = "gpu", target_os = "macos")))]
        let mut rt_b = SceneRuntime::new(&b);
        rt_b.set_time_context(scale, dt);
        let jit_writes = self.jit.execute_with_env_validated(
            &self.jit_key,
            &mut rt_b,
            &mut env_b,
            WorldId(0),
            WorldVersion(0),
        )?;

        if int_writes != jit_writes {
            return Err(error(Status::EirInvalid, 50));
        }
        // Both backends share the emit/schedule contract: their event streams
        // and dynamic event queues must agree too.
        if env_a.events != env_b.events || env_a.queue != env_b.queue {
            return Err(error(Status::EirInvalid, 50));
        }
        // RFC-0048: the per-site history (deriv / zero-crossing), cross
        // timestamps, and the calendar's insertion counter are derived signals,
        // but the two backends must still derive them identically (a divergence
        // would surface as a different write the *next* step).
        if env_a.hist != env_b.hist
            || env_a.cross_time != env_b.cross_time
            || env_a.next_seq != env_b.next_seq
        {
            return Err(error(Status::EirInvalid, 50));
        }
        // RFC-0049: the time scale is execution-context state derived during the
        // step; a divergence here would surface as a different clock a step
        // later, so it is compared like the other derived state.
        if env_a.time_scale != env_b.time_scale {
            return Err(error(Status::EirInvalid, 50));
        }
        // RFC-0048 slice C2: resources are execution-context state (like the
        // calendar), so the two backends must derive identical busy counts.
        if env_a.resources != env_b.resources {
            return Err(error(Status::EirInvalid, 50));
        }
        // RFC-0037: bulk field sweeps live in the dense overlays rather than the
        // write list, so require byte-identical overlays too.
        if rt_a.field_overlays() != rt_b.field_overlays() {
            return Err(error(Status::EirInvalid, 50));
        }
        let overlays = rt_a.take_overlays();
        // An invariant violation fails the step before any write is applied.
        self.check_invariants(&int_writes)?;
        self.check_gillespie_budget(&int_writes)?;
        // Advance the live env to match the interpreter's consumed random state,
        // so random streams accumulate deterministically across steps.
        self.env = env_a;
        apply_writes(&mut self.scene, &int_writes)?;
        crate::physics_eir::flush_overlays(&mut self.scene, &overlays);
        if self.finite_check {
            self.assert_finite()?;
        }
        // Copy the conserved writes before the borrow ends.
        let cw: Vec<WorldWrite> = int_writes.clone();
        self.check_conserved(&cw)?;
        self.advance_clock(dt);
        Ok(int_writes)
    }

    pub fn step_cross_n(&mut self, n: u64) -> Result<()> {
        for _ in 0..n {
            self.step_cross()?;
        }
        Ok(())
    }

    /// Batched cross-backend stepping: `k-1` interpreter-only steps followed by
    /// one cross-verified step, so the JIT runs once per `k` steps rather than
    /// every step. Steady-state cost approaches a single backend while still
    /// cross-checking every `k` steps. `step_cross`/`step_cross_n` stay strict
    /// (per-step verification) for tests and conformance.
    pub fn step_cross_batched(&mut self, k: u32) -> Result<()> {
        let k = k.max(1);
        for _ in 1..k {
            self.step_interpreter()?;
        }
        self.step_cross()?;
        Ok(())
    }
}
