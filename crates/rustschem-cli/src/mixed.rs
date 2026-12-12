// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! Version-dispatched CLI entry points. File references are relative to the owning sheet.
use super::{
    CmdResult, Ctx, ExitCode, METADATA_ON_CPU, Path, PathBuf, SchemResult, fs, io_err,
    read_text_bounded, write_text_atomic,
};
use rustschem_core::{SchematicDb, v2::*};
use rustschem_formats::{
    hdl::{merge_rtl, verilog_a},
    partition::{implementation, partition},
};
use rustschem_layout::mixed::resolve_bits;
use rustschem_sim::hdl::{compile_va, inspect_rtl};
use serde_json::{Value, json};

#[derive(clap::Args, Debug)]
pub struct Destination {
    #[arg(long)]
    sheet: PathBuf,
    #[arg(long)]
    instance: String,
    #[arg(short = 'I', long = "include")]
    includes: Vec<PathBuf>,
    #[arg(short = 'D', long = "define")]
    defines: Vec<String>,
}
#[derive(clap::Subcommand, Debug)]
pub enum Action {
    /// Elaborate a Verilog/SystemVerilog module and place its generated symbol.
    ImportModule {
        #[arg(required=true,num_args=1..)]
        files: Vec<PathBuf>,
        #[arg(long)]
        top: String,
        #[arg(long = "param")]
        params: Vec<String>,
        #[command(flatten)]
        dest: Destination,
    },
    /// Import a Verilog-A model and cache its OpenVAF library.
    ImportVa {
        file: PathBuf,
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        #[arg(long)]
        spice: Option<PathBuf>,
        #[command(flatten)]
        dest: Destination,
    },
    /// Preview or apply an interface refresh using the stored generation baseline.
    Sync {
        sheet: PathBuf,
        #[arg(long,value_parser=["rtl"])]
        source: String,
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        base_rev: Option<String>,
    },
    /// Resolve simulation bindings and export a testbench-free implementation.
    Partition {
        sheet: PathBuf,
        #[arg(long, default_value = "functional")]
        config: String,
        #[arg(long)]
        out: PathBuf,
    },
}
impl Action {
    pub fn name(&self) -> &'static str {
        match self {
            Self::ImportModule { .. } => "import-module",
            Self::ImportVa { .. } => "import-va",
            Self::Sync { .. } => "sync",
            Self::Partition { .. } => "partition",
        }
    }
}
fn emit(ctx: &Ctx, cmd: &'static str, payload: Value) -> CmdResult {
    if ctx.text() {
        println!("{}", canonical(&payload)?)
    }
    ctx.emit(cmd, true, "ok", ctx.cpu(METADATA_ON_CPU), payload);
    Ok(ExitCode::SUCCESS)
}
pub(super) fn read_v2(ctx: &Ctx, path: &Path) -> SchemResult<Option<SheetDoc>> {
    #[derive(serde::Deserialize)]
    struct Header {
        schema: String,
    }
    let s = read_text_bounded(path, &ctx.limits)?;
    if parse::<Header>(&s)?.schema != SHEET_SCHEMA_V2 {
        return Ok(None);
    }
    SheetDoc::from_json_str(&s, &ctx.limits).map(Some)
}
fn dir(path: &Path) -> SchemResult<PathBuf> {
    let d = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(d)
        .and_then(|_| d.canonicalize())
        .map_err(|e| io_err(d, &e))
}
fn relative(base: &Path, path: &Path) -> SchemResult<String> {
    let abs = path.canonicalize().map_err(|e| io_err(path, &e))?;
    let common = abs
        .components()
        .zip(base.components())
        .take_while(|(a, b)| a == b)
        .count();
    let mut s = PathBuf::new();
    for _ in base.components().skip(common) {
        s.push("..")
    }
    s.extend(abs.components().skip(common));
    s.to_str()
        .map(str::to_owned)
        .ok_or_else(|| invalid("non-UTF8 HDL path"))
}
fn destination(ctx: &Ctx, path: &Path) -> SchemResult<SheetDoc> {
    if !path.exists() {
        return Ok(SheetDoc::new(
            path.file_stem().and_then(|s| s.to_str()).unwrap_or("top"),
        ));
    }
    if let Some(doc) = read_v2(ctx, path)? {
        return Ok(doc);
    }
    let db = SchematicDb::from_json_str(&read_text_bounded(path, &ctx.limits)?, &ctx.limits)?;
    let v = db.to_canonical_doc();
    if !v.instances.is_empty() || !v.subsheets.is_empty() {
        return Err(invalid(
            "v1 device or subsheet migration needs explicit cell views",
        ));
    }
    let mut d = SheetDoc::new(v.name);
    d.pdk = v.pdk;
    d.grid_mgu = v.grid_mgu;
    d.description = v.description;
    d.params = v.params;
    d.wires = v.wires;
    d.junctions = v.junctions;
    d.labels = v.labels;
    d.analyses = v.analyses;
    d.annotations = v.annotations;
    for p in v.ports {
        d.ports.push(PortRec {
            port_id: p.name.clone(),
            name: p.name,
            shape: if p.bus_width <= 1 {
                PortShape::Scalar
            } else {
                PortShape::Packed {
                    left: i64::from(p.bus_width) - 1,
                    right: 0,
                }
            },
            signed: false,
            domain_id: None,
            direction: match p.direction {
                rustschem_core::PinDirection::Input => PortDirection::Input,
                rustschem_core::PinDirection::Output => PortDirection::Output,
                _ => PortDirection::Inout,
            },
            discipline: Discipline::Electrical,
            pos: p.pos,
            orientation: p.orientation,
        })
    }
    Ok(d)
}
fn symbol_path(dir: &Path, c: &Cell) -> SchemResult<PathBuf> {
    let name = c
        .symbol_file
        .as_deref()
        .ok_or_else(|| invalid("missing symbol path"))?;
    let p = Path::new(name);
    if p.file_name() != Some(p.as_os_str()) || p.extension().is_none_or(|s| s != "rsym") {
        return Err(invalid("symbol must be a sibling .rsym file"));
    }
    Ok(dir.join(p))
}
fn place(ctx: &Ctx, dest: Destination, mut cell: Cell, cache: Option<Value>) -> SchemResult<Value> {
    let mut sheet = destination(ctx, &dest.sheet)?;
    let base = dir(&dest.sheet)?;
    let file = symbol_path(&base, &cell)?;
    let mut i = sheet.new_instance(&dest.instance, &cell.id);
    i.cell_id = Some(cell.id.clone());
    if let Some(src) = &cell.rtl {
        for ov in &src.params {
            let (k, v) = ov
                .split_once('=')
                .ok_or_else(|| invalid("expected param K=V"))?;
            i.params.insert(
                k.into(),
                parse(v).unwrap_or_else(|_| ParamValue::Text(v.into())),
            );
        }
    }
    let right = sheet
        .instances
        .iter()
        .map(|x| {
            x.origin.x
                + sheet
                    .cells
                    .get(x.cell())
                    .map_or(0, |c| c.symbol.body.body_bbox.max_x)
        })
        .max();
    if let Some(x) = right {
        i.origin.x = x + 10 * rustschem_core::GRID_STEP_MGU - cell.symbol.body.body_bbox.min_x
    }
    let sym = canonical(&cell.symbol)?;
    cell.symbol_file_sha256 = Some(digest(&sym));
    let mut ops = vec![];
    if let Some(old) = sheet.cells.get(&cell.id) {
        if old.generated != cell.generated
            || old.views != cell.views
            || old.rtl != cell.rtl
            || old.va != cell.va
        {
            return Err(invalid(
                "cell already exists with different sources or parameters; sync first",
            ));
        }
    } else {
        if file.exists() && read_text_bounded(&file, &ctx.limits)? != sym {
            return Err(invalid("refusing to overwrite existing symbol"));
        }
        ops.push(EditOp::PutCell {
            cell: Box::new(cell.clone()),
        });
    }
    ops.push(EditOp::AddInstance {
        instance: Box::new(i.clone()),
    });
    EditBatch {
        schema: EDIT_SCHEMA_V2.into(),
        base_rev: None,
        ops,
    }
    .apply(&mut sheet, &ctx.limits)?;
    if !file.exists() {
        write_text_atomic(&file, &sym)?
    }
    write_text_atomic(&dest.sheet, &canonical(&sheet)?)?;
    Ok(
        json!({"rev":sheet.revision_sha256()?,"instance":i.refdes,"uid":i.uid,"cell_id":cell.id,"symbol":cell.symbol_file,"rtl":cell.rtl,"cache":cache,"parameters":cell.parameters,"requires_transient_qualification":cell.requires_transient_qualification}),
    )
}
pub(super) fn run(ctx: &Ctx, action: Action) -> CmdResult {
    let name = action.name();
    let payload = match action {
        Action::ImportModule {
            files,
            top,
            params,
            dest,
        } => {
            let base = dir(&dest.sheet)?;
            let rel = |paths: &[PathBuf]| {
                paths
                    .iter()
                    .map(|p| relative(&base, p))
                    .collect::<SchemResult<Vec<_>>>()
            };
            let src = RtlSource {
                files: rel(&files)?,
                includes: rel(&dest.includes)?,
                defines: dest.defines.clone(),
                params,
                ..Default::default()
            };
            let cell = inspect_rtl(&base, &top, src)?;
            place(ctx, dest, cell, None)?
        }
        Action::ImportVa {
            file,
            cache_dir,
            spice,
            dest,
        } => {
            let base = dir(&dest.sheet)?;
            let mut cell = verilog_a(&read_text_bounded(&file, &ctx.limits)?)?;
            let cache = cache_dir.unwrap_or_else(|| base.join(".rustschem/osdi"));
            let model = compile_va(&file, &dest.includes, &dest.defines, &cache)?;
            cell.views
                .insert("va_source".into(), relative(&base, &file)?);
            cell.views
                .insert("verilog_a".into(), relative(&base, &model.path)?);
            cell.va = Some(VaSource {
                includes: dest
                    .includes
                    .iter()
                    .map(|p| relative(&base, p))
                    .collect::<SchemResult<_>>()?,
                defines: dest.defines.clone(),
                sources_sha256: model.sources_sha256.clone(),
                osdi_sha256: model.osdi_sha256.clone(),
            });
            if let Some(sp) = spice {
                cell.views.insert("spice".into(), relative(&base, &sp)?);
            }
            place(ctx, dest, cell, Some(json!(model)))?
        }
        Action::Sync {
            sheet,
            apply,
            base_rev,
            ..
        } => sync(ctx, &sheet, apply, base_rev.as_deref())?,
        Action::Partition { sheet, config, out } => {
            let base = dir(&sheet)?;
            let mut doc = implementation(
                &read_v2(ctx, &sheet)?.ok_or_else(|| invalid("partition requires v2"))?,
            )?;
            let config = if Path::new(&config).is_file() {
                let view: ViewConfig = parse(&read_text_bounded(Path::new(&config), &ctx.limits)?)?;
                check_schema(&view.schema, VIEW_CONFIG_SCHEMA_V1)?;
                let key = digest(canonical(&view)?);
                doc.view_configs.insert(key.clone(), view);
                key
            } else {
                config
            };
            let graph = resolve_bits(&doc, &ctx.limits)?;
            rustschem_sim::ams::validate_sources(&doc, &base)?;
            let bundle = partition(&doc, &graph, &base, &config)?;
            for (file, contents) in [
                ("bindings.json", &bundle.bindings),
                ("handoff/digital.sv", &bundle.digital),
                ("handoff/analog_stubs.sv", &bundle.stubs),
                ("handoff/analog.sp", &bundle.analog),
                ("handoff/power-intent.json", &bundle.power),
                ("handoff/constraints.sdc", &bundle.sdc),
                ("ams_design.json", &bundle.design),
            ] {
                write_text_atomic(&out.join(file), contents)?
            }
            json!({"config":config,"out":out,"bindings_sha256":digest(&bundle.bindings),"design_sha256":digest(&bundle.design),"erc":graph.report})
        }
    };
    emit(ctx, name, payload)
}
fn sync(ctx: &Ctx, path: &Path, apply: bool, base_rev: Option<&str>) -> SchemResult<Value> {
    let base = dir(path)?;
    let mut d = read_v2(ctx, path)?.ok_or_else(|| invalid("sync requires v2"))?;
    d.check_rev(base_rev)?;
    let old = d.revision_sha256()?;
    // Resolve the previous interface before applying any generator changes.
    let mut wired = std::collections::BTreeMap::<String, std::collections::BTreeSet<_>>::new();
    let paths = d
        .instances
        .iter()
        .map(|i| (i.hier_path(&d.name), i.cell()))
        .collect::<std::collections::BTreeMap<_, _>>();
    for e in resolve_bits(&d, &ctx.limits)?.connected {
        if let Some(path) = e.instance_path {
            wired
                .entry(paths[&path].to_owned())
                .or_default()
                .insert((e.port_id, e.declared_index));
        }
    }
    let mut changes = std::collections::BTreeMap::new();
    let mut writes = Vec::new();
    for c in d.cells.values_mut() {
        let Some(src) = c.rtl.clone() else { continue };
        let file = symbol_path(&base, c)?;
        let text = read_text_bounded(&file, &ctx.limits)?;
        if let Some(prev) = &c.symbol_file_sha256
            && prev != &digest(&text)
        {
            let disk: SymbolDoc = parse(&text)?;
            check_schema(&disk.schema, SYMBOL_SCHEMA_V2)?;
            if *prev != digest(canonical(&c.symbol)?) && disk != c.symbol {
                return Err(invalid("both embedded and external symbol were edited"));
            }
            c.symbol = disk;
        }
        let new = inspect_rtl(&base, &c.name, src)?;
        let report = merge_rtl(c, new, wired.entry(c.id.clone()).or_default())?;
        changes.insert(c.id.clone(), json!({"merge":report,"rtl":c.rtl}));
        let sym = canonical(&c.symbol)?;
        c.symbol_file_sha256 = Some(digest(&sym));
        if sym != text {
            writes.push((file, text, sym));
        }
    }
    if changes.is_empty() {
        return Err(invalid("no RTL cells"));
    }
    d.validate(&ctx.limits)?;
    let rev = d.revision_sha256()?;
    if apply {
        let current = read_v2(ctx, path)?.ok_or_else(|| invalid("sheet changed"))?;
        current.check_rev(Some(&old))?;
        for (path, text, _) in &writes {
            if &read_text_bounded(path, &ctx.limits)? != text {
                return Err(invalid("symbol changed during refresh"));
            }
        }
        for (file, _, sym) in writes {
            write_text_atomic(&file, &sym)?
        }
        if rev != old {
            write_text_atomic(path, &canonical(&d)?)?
        }
    }
    Ok(json!({"base_rev":old,"rev":rev,"applied":apply,"changes":changes}))
}
pub(super) fn inspect(ctx: &Ctx, d: &SheetDoc) -> CmdResult {
    let g = resolve_bits(d, &ctx.limits)?;
    emit(
        ctx,
        "inspect",
        json!({"schema":d.schema,"name":d.name,"rev":d.revision_sha256()?,"elec_rev":d.electrical_revision_sha256_with(&g)?,"instance_count":d.instances.len(),"port_count":d.ports.len(),"wire_count":d.wires.len(),"bit_nets":g.nets,"cells":d.cells}),
    )
}
pub(super) fn erc(ctx: &Ctx, d: &SheetDoc, strict: bool) -> CmdResult {
    let g = resolve_bits(d, &ctx.limits)?;
    if ctx.text() {
        println!("{}", canonical(&g.report)?)
    }
    ctx.emit(
        "erc",
        g.report.ok,
        if g.report.ok { "ok" } else { "erc_failed" },
        ctx.cpu(METADATA_ON_CPU),
        json!({"sheet":d.name,"strict":strict,"report":g.report}),
    );
    Ok(ExitCode::from(u8::from(!g.report.ok)))
}
pub(super) fn edit(
    ctx: &Ctx,
    path: &Path,
    mut sheet: SheetDoc,
    ops: &Path,
    rev: Option<String>,
    route: bool,
    dry: bool,
) -> CmdResult {
    if route {
        return Err(invalid("v2 automatic routing is unsupported").into());
    }
    sheet.check_rev(rev.as_deref())?;
    let batch: EditBatch = parse(&read_text_bounded(ops, &ctx.limits)?)?;
    batch.apply(&mut sheet, &ctx.limits)?;
    if !dry {
        write_text_atomic(path, &canonical(&sheet)?)?
    }
    emit(
        ctx,
        "edit",
        json!({"rev":sheet.revision_sha256()?,"dry_run":dry}),
    )
}
