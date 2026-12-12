//! Rich interconnected **Tech & Movies Knowledge Graph** demo dataset seeder for Graph Studio.

use graph_core::{GraphStore, NodeId, PropertyMap, PropertyValue, Result};

/// Summary of entities created by [`seed_demo_graph`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeedSummary {
    /// Number of nodes inserted into the store.
    pub nodes_created: usize,
    /// Number of edges inserted into the store.
    pub edges_created: usize,
}

fn props(entries: Vec<(&str, PropertyValue)>) -> PropertyMap {
    let mut map = PropertyMap::new();
    for (k, v) in entries {
        map.insert(k.to_owned(), v);
    }
    map
}

fn labels(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

/// Populates `store` with a rich, interconnected Tech & Movies Knowledge Graph featuring
/// `:Person`, `:Company`, `:Technology`, `:City`, and `:Movie` nodes connected by
/// `:KNOWS`, `:WORKS_AT`, `:BUILT`, `:BASED_IN`, `:DIRECTED`, and `:ACTED_IN` edges.
pub fn seed_demo_graph<S: GraphStore>(store: &mut S) -> Result<SeedSummary> {
    let node_specs: Vec<(Vec<String>, PropertyMap)> = vec![
        // --- People (0..11) ---
        (
            labels(&["Person"]),
            props(vec![
                ("name", PropertyValue::from("Ada Lovelace")),
                ("role", PropertyValue::from("Principal Systems Architect")),
                ("born", PropertyValue::from(1988_i64)),
                ("score", PropertyValue::from(98.5_f64)),
                ("active", PropertyValue::from(true)),
            ]),
        ),
        (
            labels(&["Person"]),
            props(vec![
                ("name", PropertyValue::from("Graydon Hoare")),
                ("role", PropertyValue::from("Language Designer")),
                ("born", PropertyValue::from(1975_i64)),
                ("score", PropertyValue::from(96.0_f64)),
                ("active", PropertyValue::from(true)),
            ]),
        ),
        (
            labels(&["Person"]),
            props(vec![
                ("name", PropertyValue::from("Linus Torvalds")),
                ("role", PropertyValue::from("Kernel Architect")),
                ("born", PropertyValue::from(1969_i64)),
                ("score", PropertyValue::from(99.2_f64)),
                ("active", PropertyValue::from(true)),
            ]),
        ),
        (
            labels(&["Person"]),
            props(vec![
                ("name", PropertyValue::from("Grace Hopper")),
                ("role", PropertyValue::from("Compiler Pioneer")),
                ("born", PropertyValue::from(1982_i64)),
                ("score", PropertyValue::from(97.4_f64)),
                ("active", PropertyValue::from(true)),
            ]),
        ),
        (
            labels(&["Person"]),
            props(vec![
                ("name", PropertyValue::from("Alan Turing")),
                ("role", PropertyValue::from("Research Scientist")),
                ("born", PropertyValue::from(1984_i64)),
                ("score", PropertyValue::from(99.0_f64)),
                ("active", PropertyValue::from(true)),
            ]),
        ),
        (
            labels(&["Person"]),
            props(vec![
                ("name", PropertyValue::from("Maya Chen")),
                ("role", PropertyValue::from("Graph Engine Lead")),
                ("born", PropertyValue::from(1992_i64)),
                ("score", PropertyValue::from(93.8_f64)),
                ("active", PropertyValue::from(true)),
            ]),
        ),
        (
            labels(&["Person"]),
            props(vec![
                ("name", PropertyValue::from("Keanu Reeves")),
                ("role", PropertyValue::from("Actor")),
                ("born", PropertyValue::from(1964_i64)),
                ("score", PropertyValue::from(94.5_f64)),
                ("active", PropertyValue::from(true)),
            ]),
        ),
        (
            labels(&["Person"]),
            props(vec![
                ("name", PropertyValue::from("Carrie-Anne Moss")),
                ("role", PropertyValue::from("Actor")),
                ("born", PropertyValue::from(1967_i64)),
                ("score", PropertyValue::from(91.2_f64)),
                ("active", PropertyValue::from(true)),
            ]),
        ),
        (
            labels(&["Person"]),
            props(vec![
                ("name", PropertyValue::from("Lana Wachowski")),
                ("role", PropertyValue::from("Film Director")),
                ("born", PropertyValue::from(1965_i64)),
                ("score", PropertyValue::from(92.0_f64)),
                ("active", PropertyValue::from(true)),
            ]),
        ),
        (
            labels(&["Person"]),
            props(vec![
                ("name", PropertyValue::from("Christopher Nolan")),
                ("role", PropertyValue::from("Film Director")),
                ("born", PropertyValue::from(1970_i64)),
                ("score", PropertyValue::from(95.6_f64)),
                ("active", PropertyValue::from(true)),
            ]),
        ),
        (
            labels(&["Person"]),
            props(vec![
                ("name", PropertyValue::from("Cillian Murphy")),
                ("role", PropertyValue::from("Actor")),
                ("born", PropertyValue::from(1976_i64)),
                ("score", PropertyValue::from(93.1_f64)),
                ("active", PropertyValue::from(true)),
            ]),
        ),
        (
            labels(&["Person"]),
            props(vec![
                ("name", PropertyValue::from("Sofia Rossi")),
                ("role", PropertyValue::from("Visual Effects Engineer")),
                ("born", PropertyValue::from(1990_i64)),
                ("score", PropertyValue::from(89.7_f64)),
                ("active", PropertyValue::from(true)),
            ]),
        ),
        // --- Companies (12..16) ---
        (
            labels(&["Company"]),
            props(vec![
                ("name", PropertyValue::from("Mozilla")),
                ("founded", PropertyValue::from(1998_i64)),
                ("industry", PropertyValue::from("Open Web & Systems")),
                ("employees", PropertyValue::from(750_i64)),
            ]),
        ),
        (
            labels(&["Company"]),
            props(vec![
                ("name", PropertyValue::from("Linux Foundation")),
                ("founded", PropertyValue::from(2000_i64)),
                (
                    "industry",
                    PropertyValue::from("Open Source Infrastructure"),
                ),
                ("employees", PropertyValue::from(420_i64)),
            ]),
        ),
        (
            labels(&["Company"]),
            props(vec![
                ("name", PropertyValue::from("DeepMind")),
                ("founded", PropertyValue::from(2010_i64)),
                ("industry", PropertyValue::from("AI Research")),
                ("employees", PropertyValue::from(2500_i64)),
            ]),
        ),
        (
            labels(&["Company"]),
            props(vec![
                ("name", PropertyValue::from("Syncopy")),
                ("founded", PropertyValue::from(2001_i64)),
                ("industry", PropertyValue::from("Film Production")),
                ("employees", PropertyValue::from(65_i64)),
            ]),
        ),
        (
            labels(&["Company"]),
            props(vec![
                ("name", PropertyValue::from("Warner Bros")),
                ("founded", PropertyValue::from(1923_i64)),
                ("industry", PropertyValue::from("Entertainment Studio")),
                ("employees", PropertyValue::from(8000_i64)),
            ]),
        ),
        // --- Technologies (17..22) ---
        (
            labels(&["Technology"]),
            props(vec![
                ("name", PropertyValue::from("Rust")),
                ("year", PropertyValue::from(2015_i64)),
                ("paradigm", PropertyValue::from("Systems / Ownership")),
                ("stars", PropertyValue::from(98500_i64)),
            ]),
        ),
        (
            labels(&["Technology"]),
            props(vec![
                ("name", PropertyValue::from("Linux Kernel")),
                ("year", PropertyValue::from(1991_i64)),
                ("paradigm", PropertyValue::from("OS Kernel")),
                ("stars", PropertyValue::from(182000_i64)),
            ]),
        ),
        (
            labels(&["Technology"]),
            props(vec![
                ("name", PropertyValue::from("LLVM")),
                ("year", PropertyValue::from(2003_i64)),
                ("paradigm", PropertyValue::from("Compiler Toolchain")),
                ("stars", PropertyValue::from(29400_i64)),
            ]),
        ),
        (
            labels(&["Technology"]),
            props(vec![
                ("name", PropertyValue::from("WebAssembly")),
                ("year", PropertyValue::from(2017_i64)),
                ("paradigm", PropertyValue::from("Portable Bytecode")),
                ("stars", PropertyValue::from(41000_i64)),
            ]),
        ),
        (
            labels(&["Technology"]),
            props(vec![
                ("name", PropertyValue::from("Cypher")),
                ("year", PropertyValue::from(2011_i64)),
                ("paradigm", PropertyValue::from("Graph Query Language")),
                ("stars", PropertyValue::from(16200_i64)),
            ]),
        ),
        (
            labels(&["Technology"]),
            props(vec![
                ("name", PropertyValue::from("RustGraphDB")),
                ("year", PropertyValue::from(2026_i64)),
                ("paradigm", PropertyValue::from("Embedded Property Graph")),
                ("stars", PropertyValue::from(12400_i64)),
            ]),
        ),
        // --- Cities (23..27) ---
        (
            labels(&["City"]),
            props(vec![
                ("name", PropertyValue::from("San Francisco")),
                ("country", PropertyValue::from("USA")),
                ("population", PropertyValue::from(873965_i64)),
            ]),
        ),
        (
            labels(&["City"]),
            props(vec![
                ("name", PropertyValue::from("London")),
                ("country", PropertyValue::from("UK")),
                ("population", PropertyValue::from(8982000_i64)),
            ]),
        ),
        (
            labels(&["City"]),
            props(vec![
                ("name", PropertyValue::from("Helsinki")),
                ("country", PropertyValue::from("Finland")),
                ("population", PropertyValue::from(656920_i64)),
            ]),
        ),
        (
            labels(&["City"]),
            props(vec![
                ("name", PropertyValue::from("Berlin")),
                ("country", PropertyValue::from("Germany")),
                ("population", PropertyValue::from(3645000_i64)),
            ]),
        ),
        (
            labels(&["City"]),
            props(vec![
                ("name", PropertyValue::from("Los Angeles")),
                ("country", PropertyValue::from("USA")),
                ("population", PropertyValue::from(3898747_i64)),
            ]),
        ),
        // --- Movies (28..31) ---
        (
            labels(&["Movie"]),
            props(vec![
                ("title", PropertyValue::from("The Matrix")),
                ("released", PropertyValue::from(1999_i64)),
                ("rating", PropertyValue::from(8.7_f64)),
                ("genre", PropertyValue::from("Sci-Fi")),
            ]),
        ),
        (
            labels(&["Movie"]),
            props(vec![
                ("title", PropertyValue::from("Inception")),
                ("released", PropertyValue::from(2010_i64)),
                ("rating", PropertyValue::from(8.8_f64)),
                ("genre", PropertyValue::from("Sci-Fi Thriller")),
            ]),
        ),
        (
            labels(&["Movie"]),
            props(vec![
                ("title", PropertyValue::from("Oppenheimer")),
                ("released", PropertyValue::from(2023_i64)),
                ("rating", PropertyValue::from(8.4_f64)),
                ("genre", PropertyValue::from("Historical Drama")),
            ]),
        ),
        (
            labels(&["Movie"]),
            props(vec![
                ("title", PropertyValue::from("The Imitation Game")),
                ("released", PropertyValue::from(2014_i64)),
                ("rating", PropertyValue::from(8.0_f64)),
                ("genre", PropertyValue::from("Biography")),
            ]),
        ),
    ];

    let ids = store.create_nodes_batch(node_specs)?;
    let n = |idx: usize| -> NodeId { ids[idx] };

    // Named indices for clarity
    let ada = n(0);
    let graydon = n(1);
    let linus = n(2);
    let grace = n(3);
    let alan = n(4);
    let maya = n(5);
    let keanu = n(6);
    let carrie = n(7);
    let lana = n(8);
    let nolan = n(9);
    let cillian = n(10);
    let sofia = n(11);

    let mozilla = n(12);
    let linux_fdn = n(13);
    let deepmind = n(14);
    let syncopy = n(15);
    let warner = n(16);

    let rust_lang = n(17);
    let linux_kernel = n(18);
    let llvm = n(19);
    let wasm = n(20);
    let cypher = n(21);
    let rust_graph_db = n(22);

    let sf = n(23);
    let london = n(24);
    let helsinki = n(25);
    let berlin = n(26);
    let la = n(27);

    let matrix = n(28);
    let inception = n(29);
    let oppenheimer = n(30);
    let imitation_game = n(31);

    let edge_specs: Vec<(NodeId, NodeId, String, PropertyMap)> = vec![
        // --- KNOWS social & collaboration bridge (tech <-> cinema) ---
        (
            ada,
            graydon,
            "KNOWS".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2016_i64)),
                ("strength", PropertyValue::from(0.95_f64)),
            ]),
        ),
        (
            ada,
            alan,
            "KNOWS".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2014_i64)),
                ("strength", PropertyValue::from(0.98_f64)),
            ]),
        ),
        (
            ada,
            maya,
            "KNOWS".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2020_i64)),
                ("strength", PropertyValue::from(0.92_f64)),
            ]),
        ),
        (
            graydon,
            linus,
            "KNOWS".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2012_i64)),
                ("strength", PropertyValue::from(0.84_f64)),
            ]),
        ),
        (
            graydon,
            grace,
            "KNOWS".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2011_i64)),
                ("strength", PropertyValue::from(0.90_f64)),
            ]),
        ),
        (
            grace,
            maya,
            "KNOWS".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2019_i64)),
                ("strength", PropertyValue::from(0.88_f64)),
            ]),
        ),
        (
            maya,
            sofia,
            "KNOWS".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2021_i64)),
                ("strength", PropertyValue::from(0.91_f64)),
            ]),
        ),
        (
            sofia,
            lana,
            "KNOWS".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2018_i64)),
                ("strength", PropertyValue::from(0.86_f64)),
            ]),
        ),
        (
            sofia,
            nolan,
            "KNOWS".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2022_i64)),
                ("strength", PropertyValue::from(0.82_f64)),
            ]),
        ),
        (
            lana,
            keanu,
            "KNOWS".to_owned(),
            props(vec![
                ("since", PropertyValue::from(1998_i64)),
                ("strength", PropertyValue::from(0.96_f64)),
            ]),
        ),
        (
            keanu,
            carrie,
            "KNOWS".to_owned(),
            props(vec![
                ("since", PropertyValue::from(1998_i64)),
                ("strength", PropertyValue::from(0.95_f64)),
            ]),
        ),
        (
            nolan,
            cillian,
            "KNOWS".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2005_i64)),
                ("strength", PropertyValue::from(0.97_f64)),
            ]),
        ),
        (
            alan,
            nolan,
            "KNOWS".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2015_i64)),
                ("strength", PropertyValue::from(0.75_f64)),
            ]),
        ),
        // --- WORKS_AT ---
        (
            graydon,
            mozilla,
            "WORKS_AT".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2006_i64)),
                ("title", PropertyValue::from("Principal Engineer")),
            ]),
        ),
        (
            linus,
            linux_fdn,
            "WORKS_AT".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2007_i64)),
                ("title", PropertyValue::from("Fellow")),
            ]),
        ),
        (
            ada,
            deepmind,
            "WORKS_AT".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2019_i64)),
                ("title", PropertyValue::from("Staff Architect")),
            ]),
        ),
        (
            alan,
            deepmind,
            "WORKS_AT".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2014_i64)),
                ("title", PropertyValue::from("Distinguished Scientist")),
            ]),
        ),
        (
            maya,
            mozilla,
            "WORKS_AT".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2020_i64)),
                ("title", PropertyValue::from("Lead Engine Engineer")),
            ]),
        ),
        (
            grace,
            linux_fdn,
            "WORKS_AT".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2018_i64)),
                ("title", PropertyValue::from("Compiler Advisor")),
            ]),
        ),
        (
            nolan,
            syncopy,
            "WORKS_AT".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2001_i64)),
                ("title", PropertyValue::from("Co-Founder")),
            ]),
        ),
        (
            lana,
            warner,
            "WORKS_AT".to_owned(),
            props(vec![
                ("since", PropertyValue::from(1999_i64)),
                ("title", PropertyValue::from("Director & Writer")),
            ]),
        ),
        (
            sofia,
            syncopy,
            "WORKS_AT".to_owned(),
            props(vec![
                ("since", PropertyValue::from(2021_i64)),
                ("title", PropertyValue::from("VFX Simulation Lead")),
            ]),
        ),
        // --- BUILT ---
        (
            graydon,
            rust_lang,
            "BUILT".to_owned(),
            props(vec![("role", PropertyValue::from("Original Creator"))]),
        ),
        (
            mozilla,
            rust_lang,
            "BUILT".to_owned(),
            props(vec![("role", PropertyValue::from("Sponsor & Incubator"))]),
        ),
        (
            mozilla,
            wasm,
            "BUILT".to_owned(),
            props(vec![("role", PropertyValue::from("Co-Designer"))]),
        ),
        (
            linus,
            linux_kernel,
            "BUILT".to_owned(),
            props(vec![("role", PropertyValue::from("Creator & Maintainer"))]),
        ),
        (
            grace,
            llvm,
            "BUILT".to_owned(),
            props(vec![("role", PropertyValue::from("Optimizer Contributor"))]),
        ),
        (
            ada,
            rust_graph_db,
            "BUILT".to_owned(),
            props(vec![(
                "role",
                PropertyValue::from("Storage & Arena Design"),
            )]),
        ),
        (
            maya,
            rust_graph_db,
            "BUILT".to_owned(),
            props(vec![("role", PropertyValue::from("Cypher Query Engine"))]),
        ),
        (
            maya,
            cypher,
            "BUILT".to_owned(),
            props(vec![("role", PropertyValue::from("Parser & Planner"))]),
        ),
        (
            rust_graph_db,
            rust_lang,
            "BUILT".to_owned(),
            props(vec![("role", PropertyValue::from("Implemented In"))]),
        ),
        // --- BASED_IN ---
        (
            ada,
            london,
            "BASED_IN".to_owned(),
            props(vec![("primary", PropertyValue::from(true))]),
        ),
        (
            alan,
            london,
            "BASED_IN".to_owned(),
            props(vec![("primary", PropertyValue::from(true))]),
        ),
        (
            deepmind,
            london,
            "BASED_IN".to_owned(),
            props(vec![("hq", PropertyValue::from(true))]),
        ),
        (
            graydon,
            sf,
            "BASED_IN".to_owned(),
            props(vec![("primary", PropertyValue::from(true))]),
        ),
        (
            mozilla,
            sf,
            "BASED_IN".to_owned(),
            props(vec![("hq", PropertyValue::from(true))]),
        ),
        (
            linux_fdn,
            sf,
            "BASED_IN".to_owned(),
            props(vec![("hq", PropertyValue::from(true))]),
        ),
        (
            linus,
            helsinki,
            "BASED_IN".to_owned(),
            props(vec![("origin", PropertyValue::from(true))]),
        ),
        (
            maya,
            berlin,
            "BASED_IN".to_owned(),
            props(vec![("primary", PropertyValue::from(true))]),
        ),
        (
            sofia,
            berlin,
            "BASED_IN".to_owned(),
            props(vec![("primary", PropertyValue::from(true))]),
        ),
        (
            grace,
            sf,
            "BASED_IN".to_owned(),
            props(vec![("primary", PropertyValue::from(true))]),
        ),
        (
            keanu,
            la,
            "BASED_IN".to_owned(),
            props(vec![("primary", PropertyValue::from(true))]),
        ),
        (
            lana,
            la,
            "BASED_IN".to_owned(),
            props(vec![("primary", PropertyValue::from(true))]),
        ),
        (
            warner,
            la,
            "BASED_IN".to_owned(),
            props(vec![("hq", PropertyValue::from(true))]),
        ),
        (
            nolan,
            london,
            "BASED_IN".to_owned(),
            props(vec![("primary", PropertyValue::from(true))]),
        ),
        (
            syncopy,
            london,
            "BASED_IN".to_owned(),
            props(vec![("hq", PropertyValue::from(true))]),
        ),
        // --- DIRECTED ---
        (
            lana,
            matrix,
            "DIRECTED".to_owned(),
            props(vec![("year", PropertyValue::from(1999_i64))]),
        ),
        (
            nolan,
            inception,
            "DIRECTED".to_owned(),
            props(vec![("year", PropertyValue::from(2010_i64))]),
        ),
        (
            nolan,
            oppenheimer,
            "DIRECTED".to_owned(),
            props(vec![("year", PropertyValue::from(2023_i64))]),
        ),
        // --- ACTED_IN ---
        (
            keanu,
            matrix,
            "ACTED_IN".to_owned(),
            props(vec![
                ("character", PropertyValue::from("Neo")),
                ("lead", PropertyValue::from(true)),
            ]),
        ),
        (
            carrie,
            matrix,
            "ACTED_IN".to_owned(),
            props(vec![
                ("character", PropertyValue::from("Trinity")),
                ("lead", PropertyValue::from(true)),
            ]),
        ),
        (
            cillian,
            inception,
            "ACTED_IN".to_owned(),
            props(vec![
                ("character", PropertyValue::from("Robert Fischer")),
                ("lead", PropertyValue::from(false)),
            ]),
        ),
        (
            cillian,
            oppenheimer,
            "ACTED_IN".to_owned(),
            props(vec![
                ("character", PropertyValue::from("J. Robert Oppenheimer")),
                ("lead", PropertyValue::from(true)),
            ]),
        ),
        // --- Thematic link for Imitation Game (Alan Turing inspired) ---
        (
            alan,
            imitation_game,
            "KNOWS".to_owned(),
            props(vec![(
                "context",
                PropertyValue::from("Biographical Subject"),
            )]),
        ),
    ];

    let edge_ids = store.create_edges_batch(edge_specs)?;

    Ok(SeedSummary {
        nodes_created: ids.len(),
        edges_created: edge_ids.len(),
    })
}
