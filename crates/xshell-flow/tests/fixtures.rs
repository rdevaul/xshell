use std::path::PathBuf;
use xshell_flow::Flow;

/// The package directory, read when the test runs. `cargo test` sets
/// `CARGO_MANIFEST_DIR` for each test process. The compile-time `env!` form
/// is baked into the binary, and Cargo does not rebuild when only the checkout
/// path changes, so a test binary reused from another checkout (for example
/// one built into a shared target directory) would look in that old,
/// possibly deleted, location.
fn manifest_dir() -> PathBuf {
    PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR")
            .expect("CARGO_MANIFEST_DIR is unset; run the tests through cargo"),
    )
}

fn fixture_path(name: &str) -> PathBuf {
    manifest_dir()
        .join("../../fixtures/futureshell/flows")
        .join(name)
}

fn load(name: &str) -> Flow {
    let source = std::fs::read(fixture_path(name)).unwrap();
    serde_json::from_slice(&source).unwrap()
}

#[test]
fn golden_flows_parse_and_validate() {
    let fixtures = [
        (
            "linear.json",
            "ade51a0cd97470d74f4b2046c7647b718c630c0f80a5ee372d1137224ab0e107",
        ),
        (
            "branch.json",
            "313be4f9975f4b8b001d9bfc2bca234577db410a405cdea731c9684a03a49244",
        ),
        (
            "parallel-join.json",
            "4daf05c9f44095c3f5d7728ee142db4157b7622039bb6416a30c1fde0f5f2d90",
        ),
        (
            "bounded-loop.json",
            "ad1094134ec0abe746865016a4be7e29e6f61ecdf99df014d1eebcacc985030e",
        ),
    ];
    for (name, expected_hash) in fixtures {
        let flow = load(name);
        if let Err(error) = flow.validate() {
            panic!("{name} was invalid: {error}");
        }
        assert_eq!(flow.semantic_hash().unwrap().to_string(), expected_hash);
    }
}

#[test]
fn semantic_hash_ignores_layout_labels_and_declaration_order() {
    let original = load("linear.json");
    let mut edited = original.clone();
    edited.annotations.insert("ui.theme".into(), "dark".into());
    edited.nodes[0].label = Some("A prettier input label".into());
    edited.nodes[0]
        .annotations
        .insert("ui.position".into(), serde_json::json!([900, 42]));
    edited.nodes.reverse();
    edited.edges.reverse();
    edited.regions[0].nodes.reverse();

    assert_eq!(
        original.semantic_hash().unwrap(),
        edited.semantic_hash().unwrap()
    );
    assert_eq!(
        xshell_flow::canonical_semantic_bytes(&original).unwrap(),
        xshell_flow::canonical_semantic_bytes(&edited).unwrap()
    );
}

#[test]
fn feedback_is_valid_only_in_a_bounded_loop() {
    let mut flow = load("bounded-loop.json");
    flow.regions.clear();
    let error = flow.validate().unwrap_err();
    assert!(
        error
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.code == "F0409")
    );
}

#[test]
fn ordinary_cycles_are_rejected() {
    let mut flow = load("bounded-loop.json");
    let feedback = flow
        .edges
        .iter_mut()
        .find(|edge| edge.id == "revised_model")
        .unwrap();
    feedback.kind = xshell_flow::EdgeKind::Data;
    let error = flow.validate().unwrap_err();
    assert!(
        error
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.code == "F0501")
    );
}

#[test]
fn incompatible_ports_are_rejected() {
    let mut flow = load("linear.json");
    flow.nodes
        .iter_mut()
        .find(|node| node.id == "solve")
        .unwrap()
        .inputs[0]
        .value_type = xshell_flow::ValueType::String;
    let error = flow.validate().unwrap_err();
    assert!(
        error
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.code == "F0404")
    );
}

#[test]
fn dot_projection_shows_contract_routes_and_loop_feedback() {
    let dot = xshell_flow::to_dot(&load("bounded-loop.json"));
    assert!(dot.contains("shape=diamond"));
    assert!(dot.contains("label=\"valid\""));
    assert!(dot.contains("label=\"invalid\""));
    assert!(dot.contains("label=\"feedback: model\""));
    assert!(dot.contains("label=\"refine [bounded loop]\""));
}

fn scope(id: &str, parent: Option<&str>) -> xshell_flow::Region {
    xshell_flow::Region {
        id: id.to_owned(),
        parent: parent.map(str::to_owned),
        nodes: Vec::new(),
        kind: xshell_flow::RegionKind::Scope,
        annotations: Default::default(),
    }
}

/// The regions `flow.validate()` reports as being on, or leading into, a
/// parent cycle.
fn regions_in_a_parent_cycle(flow: &Flow) -> Vec<String> {
    let Err(error) = flow.validate() else {
        return Vec::new();
    };
    let mut paths: Vec<_> = error
        .diagnostics()
        .iter()
        .filter(|diagnostic| diagnostic.code == "F0310")
        .map(|diagnostic| diagnostic.path.clone())
        .collect();
    paths.sort();
    paths
}

/// M-23: every region whose parents lead into a cycle is reported, and no
/// other.
#[test]
fn m23_a_region_parent_cycle_is_reported_for_each_region_that_reaches_it() {
    let mut flow = load("linear.json");
    flow.regions = vec![
        scope("root", None),
        scope("child", Some("root")),
        scope("a", Some("b")),
        scope("b", Some("a")),
        scope("into-cycle", Some("a")),
        scope("self", Some("self")),
    ];
    assert_eq!(
        regions_in_a_parent_cycle(&flow),
        [
            "regions.a.parent",
            "regions.b.parent",
            "regions.into-cycle.parent",
            "regions.self.parent"
        ]
    );
}

/// M-23: a deep, valid nesting is checked in time linear in its depth.
#[test]
fn m23_a_deep_region_nesting_validates_in_linear_time() {
    let mut flow = load("linear.json");
    let depth = 20_000;
    flow.regions = (0..depth)
        .map(|index| {
            let parent = (index > 0).then(|| format!("r{}", index - 1));
            scope(&format!("r{index}"), parent.as_deref())
        })
        .collect();
    // Declared deepest first, so each walk starts at the bottom.
    flow.regions.reverse();
    let started = std::time::Instant::now();
    assert!(regions_in_a_parent_cycle(&flow).is_empty());
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(20),
        "validating {depth} nested regions took {elapsed:?}"
    );
}
