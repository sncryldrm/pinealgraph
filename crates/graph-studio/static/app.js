(() => {
  "use strict";

  // --- Curated Label Colors (deterministic fallback for custom labels) ---
  const LABEL_COLORS = {
    Person: "#6366f1",
    Company: "#0ea5e9",
    Technology: "#10b981",
    City: "#f59e0b",
    Movie: "#ec4899",
  };
  const FALLBACK_PALETTE = [
    "#8b5cf6", "#14b8a6", "#f97316", "#e11d48", "#3b82f6",
    "#84cc16", "#06b6d4", "#d946ef", "#eab308", "#22c55e",
  ];
  const COMMUNITY_PALETTE = [
    "#06b6d4", "#8b5cf6", "#10b981", "#f59e0b", "#f43f5e", "#3b82f6",
    "#ec4899", "#84cc16", "#f97316", "#14b8a6", "#a855f7", "#eab308",
  ];

  function colorForLabel(label) {
    if (!label) return "#64748b";
    if (LABEL_COLORS[label]) return LABEL_COLORS[label];
    let hash = 0;
    for (let i = 0; i < label.length; i += 1) {
      hash = ((hash << 5) - hash + label.charCodeAt(i)) | 0;
    }
    return FALLBACK_PALETTE[Math.abs(hash) % FALLBACK_PALETTE.length];
  }

  function colorForCluster(clusterId) {
    const idx = Math.abs(Number(clusterId) || 0) % COMMUNITY_PALETTE.length;
    return COMMUNITY_PALETTE[idx];
  }

  function heatColor(t) {
    const clamped = Math.max(0, Math.min(1, Number(t) || 0));
    if (clamped < 0.35) return "#f59e0b";
    if (clamped < 0.7) return "#f97316";
    return "#f43f5e";
  }

  function formatCompactNumber(val) {
    if (typeof val !== "number" || !Number.isFinite(val)) return String(val);
    if (Number.isInteger(val)) return String(val);
    if (Math.abs(val) < 0.1) return val.toFixed(3);
    return val.toFixed(2);
  }

  function escapeHtml(value) {
    return String(value)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");
  }

  function nodeDisplayTitle(node) {
    if (!node) return "Node";
    const props = node.properties || {};
    if (props.name !== undefined && props.name !== null) return String(props.name);
    if (props.title !== undefined && props.title !== null) return String(props.title);
    if (props.uid !== undefined && props.uid !== null) return String(props.uid);
    const primary = (node.labels && node.labels[0]) ? node.labels[0] : "Node";
    return `${primary} #${node.id}`;
  }

  function formatDurationUs(us) {
    if (us === undefined || us === null) return "0 µs";
    if (us >= 1_000_000) return `${(us / 1_000_000).toFixed(2)} s`;
    if (us >= 1_000) return `${(us / 1_000).toFixed(2)} ms`;
    return `${us} µs`;
  }

  function formatOps(ops) {
    if (ops >= 1_000_000) return `${(ops / 1_000_000).toFixed(2)}M ops/s`;
    if (ops >= 1_000) return `${(ops / 1_000).toFixed(1)}k ops/s`;
    return `${ops.toFixed(1)} ops/s`;
  }

  function formatUs(us) {
    if (us >= 1_000_000) return `${(us / 1_000_000).toFixed(2)}s`;
    if (us >= 1_000) return `${(us / 1_000).toFixed(1)}ms`;
    if (us >= 10) return `${us.toFixed(1)}µs`;
    return `${us.toFixed(2)}µs`;
  }

  function formatBytes(bytes) {
    if (bytes === null || bytes === undefined || Number.isNaN(Number(bytes))) return "";
    const n = Number(bytes);
    if (n >= 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(2)} MB`;
    if (n >= 1024) return `${(n / 1024).toFixed(1)} KB`;
    return `${n} B`;
  }

  function escapeCypherIdent(name) {
    return `\`${String(name).replace(/`/g, "``")}\``;
  }

  function validateParamValue(val, path) {
    if (val === null || typeof val === "boolean" || typeof val === "string") return null;
    if (typeof val === "number") {
      return Number.isFinite(val) ? null : `${path} must be a finite number`;
    }
    if (Array.isArray(val)) {
      for (let i = 0; i < val.length; i += 1) {
        const err = validateParamValue(val[i], `${path}[${i}]`);
        if (err) return err;
      }
      return null;
    }
    return `${path} cannot be a nested JSON object`;
  }

  function parseSmartPropValue(raw) {
    const trimmed = String(raw).trim();
    if (trimmed === "") return "";
    if (trimmed === "true") return true;
    if (trimmed === "false") return false;
    if (trimmed === "null") return null;
    if (
      /^-?\d+(?:\.\d+)?$/.test(trimmed) ||
      (trimmed.startsWith("[") && trimmed.endsWith("]")) ||
      (trimmed.startsWith('"') && trimmed.endsWith('"'))
    ) {
      try {
        const parsed = JSON.parse(trimmed);
        if (validateParamValue(parsed, "value") === null) {
          return parsed;
        }
      } catch (_) {
        // Fall through to plain string
      }
    }
    return trimmed;
  }

  function csvEscape(value) {
    const str = value === null || value === undefined ? "" : String(value);
    if (/[",\r\n]/.test(str)) {
      return `"${str.replace(/"/g, '""')}"`;
    }
    return str;
  }

  function cellToCsvString(cell) {
    if (!cell) return "";
    if (cell.kind === "scalar") {
      if (cell.value === null || cell.value === undefined) return "";
      if (typeof cell.value === "object") return JSON.stringify(cell.value);
      return String(cell.value);
    }
    return cell.display || "";
  }

  // --- Quick Cypher Presets (9 Graph Analytics & Phase 6/7 + 15 Core/Advanced Presets = 24 total) ---
  const CYPHER_PRESETS = [
    // --- Graph Analytics & Phase 6/7 ---
    {
      section: "analytics",
      title: "PageRank (Sizing)",
      tag: "PAGERANK",
      desc: "Scale node radii by iterative PageRank centrality score",
      mode: "query",
      cypher: "CALL algo.pageRank(null, null, 20, 0.85) YIELD node, score\nRETURN node, score\nORDER BY score DESC",
    },
    {
      section: "analytics",
      title: "Communities (WCC)",
      tag: "WCC",
      desc: "Color nodes by weakly connected component clusters",
      mode: "query",
      cypher: "CALL algo.connectedComponents() YIELD node, componentId\nRETURN node, componentId\nORDER BY componentId",
    },
    {
      section: "analytics",
      title: "Weighted Dijkstra",
      tag: "DIJKSTRA",
      desc: "Highlight weighted shortest KNOWS path with totalCost",
      mode: "query",
      cypher: "MATCH (a:Person {name: 'Ada Lovelace'}), (b:Person {name: 'Christopher Nolan'})\nCALL algo.dijkstra(a, b, 'weight', 'KNOWS', 'BOTH') YIELD path, totalCost\nRETURN path, totalCost",
    },
    {
      section: "analytics",
      title: "Triangle Count",
      tag: "TRIANGLES",
      desc: "Detect dense cliques & heat-badge triangles per node",
      mode: "query",
      cypher: "CALL algo.triangleCount() YIELD node, triangles\nWHERE triangles > 0\nRETURN node, triangles\nORDER BY triangles DESC",
    },
    {
      section: "analytics",
      title: "Range Seek EXPLAIN",
      tag: "RANGE",
      desc: "Create (Person, score) range index & inspect PropertyRangeSeek",
      mode: "query",
      cypher: "CREATE RANGE INDEX IF NOT EXISTS FOR (p:Person) ON (p.score);\nEXPLAIN MATCH (p:Person) WHERE p.score >= 95.0 RETURN p.name, p.score LIMIT 10",
    },
    {
      section: "analytics",
      title: "Subquery COUNT { }",
      tag: "SUBQUERY",
      desc: "Filter & project friend degrees using Neo4j 5 COUNT { }",
      mode: "query",
      cypher: "MATCH (p:Person)\nWHERE COUNT { (p)-[:KNOWS]-(:Person) } >= 2\nRETURN p.name, COUNT { (p)-[:KNOWS]-(:Person) } AS friends\nORDER BY friends DESC",
    },
    {
      section: "analytics",
      title: "DB Stats (CALL)",
      tag: "STATS",
      desc: "Live graph, index, range index & constraint counts via db.stats()",
      mode: "query",
      cypher: "CALL db.stats() YIELD *",
    },
    {
      section: "analytics",
      title: "Vector Similarity",
      tag: "VECTOR",
      desc: "Score people with cosineSimilarity & euclideanDistance on 2D feature vectors",
      mode: "query",
      cypher: "MATCH (p:Person)\nWITH p, [toFloat(coalesce(p.born, 1980)) / 2000.0, coalesce(p.score, 85.0) / 100.0] AS vec\nRETURN p.name, round(cosineSimilarity(vec, [0.98, 0.96]), 4) AS cos_sim,\n       round(euclideanDistance(vec, [0.98, 0.96]), 4) AS dist\nORDER BY cos_sim DESC\nLIMIT 6",
    },
    {
      section: "analytics",
      title: "ACID Rollback",
      tag: "ACID",
      desc: "Atomic BEGIN / CREATE / ROLLBACK leaves zero ghost nodes on disk or memory",
      mode: "query",
      cypher: "BEGIN;\nCREATE (tmp:Person {name: 'TxGhost', score: 99.0});\nROLLBACK;\nMATCH (p:Person {name: 'TxGhost'}) RETURN count(p) AS ghosts_after_rollback",
    },

    // --- Core & Advanced Cypher (15) ---
    {
      section: "core",
      title: "Full Graph",
      tag: "MATCH",
      desc: "Explore all connected entities & relationships",
      mode: "query",
      cypher: "MATCH (a)-[r]->(b) RETURN a, r, b LIMIT 80",
    },
    {
      title: "2-Hop Network",
      tag: "VAR-LEN",
      desc: "Find 1-to-2 hop collaborators from Ada Lovelace",
      mode: "query",
      cypher: "MATCH (p:Person {name: 'Ada Lovelace'})-[:KNOWS*1..2]->(friend:Person)\nRETURN p, friend",
    },
    {
      title: "Shortest Path",
      tag: "BFS",
      desc: "Shortest KNOWS bridge from Ada to Christopher Nolan",
      mode: "query",
      cypher: "MATCH p = shortestPath((a:Person {name: 'Ada Lovelace'})-[:KNOWS*1..6]-(b:Person {name: 'Christopher Nolan'}))\nRETURN p",
    },
    {
      title: "OPTIONAL MATCH",
      tag: "LEFT JOIN",
      desc: "List all people with any movies they directed",
      mode: "query",
      cypher: "MATCH (p:Person)\nOPTIONAL MATCH (p)-[r:DIRECTED]->(m:Movie)\nRETURN p.name AS person, m.title AS directed_movie\nORDER BY person",
    },
    {
      title: "WITH + Aggregation",
      tag: "PIPELINE",
      desc: "Group people by city with average score",
      mode: "query",
      cypher: "MATCH (p:Person)-[:BASED_IN]->(c:City)\nWITH c.name AS city, COUNT(p) AS people, AVG(p.score) AS avg_score\nWHERE people >= 1\nRETURN city, people, avg_score\nORDER BY people DESC",
    },
    {
      title: "UNWIND + CASE",
      tag: "EXPR",
      desc: "Classify core technologies by release era",
      mode: "query",
      cypher: "UNWIND ['Rust', 'Linux Kernel', 'Cypher'] AS tech\nMATCH (t:Technology {name: tech})\nRETURN t.name AS tech, t.year AS year,\n       CASE WHEN t.year >= 2010 THEN 'Modern' ELSE 'Classic' END AS era",
    },
    {
      title: "MERGE Upsert",
      tag: "WRITE",
      desc: "Idempotently upsert WebGPU technology node",
      mode: "query",
      cypher: "MERGE (t:Technology {name: 'WebGPU'})\nON CREATE SET t.year = 2024, t.paradigm = 'GPU Compute'\nON MATCH SET t.updated = true\nRETURN t",
    },
    {
      title: "EXPLAIN Index Seek",
      tag: "PLAN",
      desc: "Inspect LabelScan vs PropertyIndexSeek on (Person, name)",
      mode: "explain",
      cypher: "MATCH (p:Person {name: 'Ada Lovelace'}) RETURN p",
    },
    {
      title: "PROFILE Aggregation",
      tag: "PROFILE",
      desc: "Live per-operator [rows, elapsed_us] on city stats",
      mode: "query",
      cypher: "PROFILE MATCH (p:Person)-[:BASED_IN]->(c:City)\nWITH c.name AS city, count(p) AS people, avg(p.score) AS avg_score\nRETURN city, people, avg_score\nORDER BY people DESC",
    },
    {
      title: "All Shortest Paths",
      tag: "ALL-BFS",
      desc: "Every minimum-hop KNOWS route from Ada to Nolan",
      mode: "query",
      cypher: "MATCH (a:Person {name: 'Ada Lovelace'}), (b:Person {name: 'Christopher Nolan'}),\n      p = allShortestPaths((a)-[:KNOWS*1..5]-(b))\nRETURN length(p) AS hops, [n IN nodes(p) | n.name] AS path",
    },
    {
      title: "Map Projection",
      tag: "MAP",
      desc: "Project person attributes with collected technologies",
      mode: "query",
      cypher: "MATCH (p:Person)-[:BUILT]->(t:Technology)\nRETURN p { .name, .role, built: collect(t.name) } AS profile\nLIMIT 10",
    },
    {
      title: "REDUCE & Power (^)",
      tag: "REDUCE",
      desc: "Fold squared values with exponentiation and REDUCE()",
      mode: "query",
      cypher: "UNWIND [1, 2, 3, 4, 5] AS n\nWITH collect(n ^ 2) AS squares\nRETURN squares, reduce(acc = 0.0, x IN squares | acc + x) AS sum_of_squares",
    },
    {
      title: "Correlated CALL",
      tag: "SUBQUERY",
      desc: "Compute KNOWS degree per person via CALL { WITH p ... }",
      mode: "query",
      cypher: "MATCH (p:Person)\nCALL { WITH p MATCH (p)-[:KNOWS]-(f:Person) RETURN count(f) AS degree }\nRETURN p.name, degree\nORDER BY degree DESC\nLIMIT 8",
    },
    {
      title: "SHOW Introspection",
      tag: "SHOW",
      desc: "Inspect live graph node labels via SHOW LABELS",
      mode: "query",
      cypher: "SHOW LABELS",
    },
    {
      title: "Parameterized ($name)",
      tag: "$PARAM",
      desc: "Bind $name in the Params drawer and traverse neighbors",
      mode: "query",
      params: { name: "Ada Lovelace" },
      cypher: "MATCH (p:Person {name: $name})-[r]-(x)\nRETURN p, r, x",
    },
  ];

  // --- Searchable Cypher Reference (72 Keywords · 11 Aggregations · 57 Functions · 11 Procedures = 151) ---
  const CYPHER_REFERENCE = [
    // --- 72 Cypher Keywords ---
    { kind: "keyword", name: "MATCH", group: "Read Clause", desc: "Match graph patterns of nodes and relationships.", snippet: "MATCH (p:Person)-[:KNOWS]->(f:Person) RETURN p, f LIMIT 20", readOnly: true },
    { kind: "keyword", name: "OPTIONAL", group: "Read Clause", desc: "Left-outer pattern match preserving unmatched rows as null (OPTIONAL MATCH).", snippet: "MATCH (p:Person) OPTIONAL MATCH (p)-[:DIRECTED]->(m:Movie) RETURN p.name, m.title", readOnly: true },
    { kind: "keyword", name: "WHERE", group: "Filter Clause", desc: "Filter matched patterns, WITH pipelines, or list comprehensions.", snippet: "MATCH (p:Person) WHERE p.score >= 95.0 RETURN p.name, p.score", readOnly: true },
    { kind: "keyword", name: "RETURN", group: "Projection", desc: "Project final expressions, entities, or aggregates from a query.", snippet: "MATCH (c:City) RETURN c.name AS city, c.country AS country", readOnly: true },
    { kind: "keyword", name: "WITH", group: "Pipeline", desc: "Chain query segments with projection, aggregation, sorting, and scope reset.", snippet: "MATCH (p:Person)-[:BASED_IN]->(c:City) WITH c.name AS city, count(p) AS n RETURN city, n ORDER BY n DESC", readOnly: true },
    { kind: "keyword", name: "UNWIND", group: "Pipeline", desc: "Expand a list expression into individual rows.", snippet: "UNWIND [1, 2, 3] AS n RETURN n, n ^ 2 AS sq", readOnly: true },
    { kind: "keyword", name: "CREATE", group: "Write Clause", desc: "Insert new nodes, relationships, or secondary indexes.", snippet: "CREATE (n:Note {title: 'Hello Graph'}) RETURN n", readOnly: false },
    { kind: "keyword", name: "MERGE", group: "Write Clause", desc: "Match an existing pattern or create it if absent.", snippet: "MERGE (t:Technology {name: 'WebGPU'}) ON CREATE SET t.year = 2024 RETURN t", readOnly: false },
    { kind: "keyword", name: "ON", group: "Write Clause", desc: "Attach ON CREATE SET or ON MATCH SET actions to MERGE.", snippet: "MERGE (t:Technology {name: 'Rust'}) ON MATCH SET t.verified = true RETURN t", readOnly: false },
    { kind: "keyword", name: "SET", group: "Write Clause", desc: "Update node/edge properties (=, +=) or add node labels.", snippet: "MATCH (p:Person {name: 'Ada Lovelace'}) SET p.featured = true RETURN p", readOnly: false },
    { kind: "keyword", name: "REMOVE", group: "Write Clause", desc: "Remove properties or labels from matched entities.", snippet: "MATCH (p:Person {name: 'Ada Lovelace'}) REMOVE p.featured RETURN p", readOnly: false },
    { kind: "keyword", name: "DELETE", group: "Write Clause", desc: "Delete relationships or isolated nodes.", snippet: "MATCH (n:Note) DELETE n", readOnly: false },
    { kind: "keyword", name: "DETACH", group: "Write Clause", desc: "Delete a node along with all incident relationships (DETACH DELETE).", snippet: "MATCH (n:Note) DETACH DELETE n", readOnly: false },
    { kind: "keyword", name: "FOREACH", group: "Control / Write", desc: "Run updating clauses for each element of a list.", snippet: "MATCH (p:Person {name: 'Ada Lovelace'}) FOREACH (tag IN ['Systems'] | SET p.tag = tag) RETURN p", readOnly: false },
    { kind: "keyword", name: "CALL", group: "Subquery / Procedure", desc: "Execute a correlated subquery CALL { ... } or built-in procedure CALL algo.*/db.*.", snippet: "MATCH (p:Person) CALL { WITH p MATCH (p)-[:KNOWS]-(f:Person) RETURN count(f) AS deg } RETURN p.name, deg ORDER BY deg DESC LIMIT 8", readOnly: true },
    { kind: "keyword", name: "UNION", group: "Composition", desc: "Combine and deduplicate results from two queries with identical columns.", snippet: "MATCH (c:City) RETURN c.name AS item UNION MATCH (t:Technology) RETURN t.name AS item", readOnly: true },
    { kind: "keyword", name: "ALL", group: "Logic / Set", desc: "UNION ALL keeps duplicates; ALL(x IN list WHERE pred) tests universal truth.", snippet: "RETURN all(x IN [2, 4, 6] WHERE x % 2 = 0) AS all_even", readOnly: true },
    { kind: "keyword", name: "AS", group: "Projection", desc: "Assign an output column or variable alias.", snippet: "MATCH (m:Movie) RETURN m.title AS film, m.rating AS score", readOnly: true },
    { kind: "keyword", name: "DISTINCT", group: "Projection", desc: "Deduplicate projected rows or aggregate inputs.", snippet: "MATCH (p:Person)-[:BASED_IN]->(c:City) RETURN DISTINCT c.country AS country", readOnly: true },
    { kind: "keyword", name: "ORDER", group: "Sorting", desc: "Order output rows with ORDER BY.", snippet: "MATCH (p:Person) RETURN p.name, p.score ORDER BY p.score DESC LIMIT 5", readOnly: true },
    { kind: "keyword", name: "BY", group: "Sorting", desc: "Companion keyword in ORDER BY.", snippet: "MATCH (m:Movie) RETURN m.title, m.released ORDER BY m.released ASC", readOnly: true },
    { kind: "keyword", name: "ASC", group: "Sorting", desc: "Ascending sort direction (default).", snippet: "MATCH (t:Technology) RETURN t.name, t.year ORDER BY t.year ASC", readOnly: true },
    { kind: "keyword", name: "ASCENDING", group: "Sorting", desc: "Full-word alias for ASC sort direction.", snippet: "MATCH (t:Technology) RETURN t.name, t.year ORDER BY t.year ASCENDING", readOnly: true },
    { kind: "keyword", name: "DESC", group: "Sorting", desc: "Descending sort direction.", snippet: "MATCH (t:Technology) RETURN t.name, t.stars ORDER BY t.stars DESC", readOnly: true },
    { kind: "keyword", name: "DESCENDING", group: "Sorting", desc: "Full-word alias for DESC sort direction.", snippet: "MATCH (t:Technology) RETURN t.name, t.stars ORDER BY t.stars DESCENDING", readOnly: true },
    { kind: "keyword", name: "SKIP", group: "Pagination", desc: "Skip the first N rows before emitting results.", snippet: "MATCH (p:Person) RETURN p.name ORDER BY p.name SKIP 3 LIMIT 5", readOnly: true },
    { kind: "keyword", name: "LIMIT", group: "Pagination", desc: "Cap output rows (pushed down early into scans/expands/unwinds).", snippet: "MATCH (p:Person) RETURN p LIMIT 5", readOnly: true },
    { kind: "keyword", name: "AND", group: "Boolean Logic", desc: "Three-valued logical conjunction.", snippet: "MATCH (p:Person) WHERE p.born >= 1980 AND p.score > 93 RETURN p.name, p.score", readOnly: true },
    { kind: "keyword", name: "OR", group: "Boolean Logic", desc: "Three-valued logical disjunction.", snippet: "MATCH (c:City) WHERE c.country = 'UK' OR c.country = 'Germany' RETURN c.name", readOnly: true },
    { kind: "keyword", name: "XOR", group: "Boolean Logic", desc: "Three-valued logical exclusive OR.", snippet: "RETURN (true XOR false) AS t, (true XOR true) AS f", readOnly: true },
    { kind: "keyword", name: "NOT", group: "Boolean Logic", desc: "Three-valued logical negation.", snippet: "MATCH (p:Person) WHERE NOT p.role = 'Actor' RETURN p.name, p.role", readOnly: true },
    { kind: "keyword", name: "IS", group: "Null Predicate", desc: "Check nullity via IS NULL or IS NOT NULL.", snippet: "MATCH (p:Person) OPTIONAL MATCH (p)-[:DIRECTED]->(m:Movie) WHERE m IS NOT NULL RETURN p.name, m.title", readOnly: true },
    { kind: "keyword", name: "NULL", group: "Literal", desc: "Missing/unknown Cypher null literal.", snippet: "RETURN coalesce(null, 'fallback') AS result", readOnly: true },
    { kind: "keyword", name: "TRUE", group: "Literal", desc: "Boolean true literal.", snippet: "MATCH (p:Person) WHERE p.active = true RETURN count(p) AS active_people", readOnly: true },
    { kind: "keyword", name: "FALSE", group: "Literal", desc: "Boolean false literal.", snippet: "RETURN false OR true AS val", readOnly: true },
    { kind: "keyword", name: "IN", group: "List / Loop", desc: "Membership check (x IN list) or iterator binding in comprehensions/REDUCE/FOREACH.", snippet: "MATCH (c:City) WHERE c.name IN ['London', 'Berlin'] RETURN c", readOnly: true },
    { kind: "keyword", name: "CONTAINS", group: "String Predicate", desc: "Case-sensitive substring predicate.", snippet: "MATCH (p:Person) WHERE p.role CONTAINS 'Architect' RETURN p.name, p.role", readOnly: true },
    { kind: "keyword", name: "STARTS", group: "String Predicate", desc: "Prefix predicate (STARTS WITH).", snippet: "MATCH (p:Person) WHERE p.name STARTS WITH 'A' RETURN p.name", readOnly: true },
    { kind: "keyword", name: "ENDS", group: "String Predicate", desc: "Suffix predicate (ENDS WITH).", snippet: "MATCH (t:Technology) WHERE t.name ENDS WITH 'Kernel' RETURN t.name", readOnly: true },
    { kind: "keyword", name: "CASE", group: "Conditional", desc: "Simple or searched conditional expression CASE ... WHEN ... THEN ... ELSE ... END.", snippet: "MATCH (m:Movie) RETURN m.title, CASE WHEN m.rating >= 8.7 THEN 'Top' ELSE 'Great' END AS tier", readOnly: true },
    { kind: "keyword", name: "WHEN", group: "Conditional", desc: "Branch condition inside CASE.", snippet: "UNWIND [1, 2, 3] AS n RETURN n, CASE n WHEN 1 THEN 'one' ELSE 'other' END AS label", readOnly: true },
    { kind: "keyword", name: "THEN", group: "Conditional", desc: "Branch result expression inside CASE.", snippet: "RETURN CASE WHEN 10 > 5 THEN 'yes' ELSE 'no' END AS check", readOnly: true },
    { kind: "keyword", name: "ELSE", group: "Conditional", desc: "Default fallback branch inside CASE.", snippet: "RETURN CASE WHEN false THEN 'a' ELSE 'fallback' END AS out", readOnly: true },
    { kind: "keyword", name: "END", group: "Conditional", desc: "Closes a CASE expression.", snippet: "RETURN CASE WHEN true THEN 1 ELSE 0 END AS bit", readOnly: true },
    { kind: "keyword", name: "EXISTS", group: "Predicate", desc: "Pattern probe EXISTS((a)-[:R]->(b)), property check EXISTS(n.prop), or subquery EXISTS { ... }.", snippet: "MATCH (p:Person) WHERE EXISTS { (p)-[:BUILT]->(:Technology) } RETURN p.name", readOnly: true },
    { kind: "keyword", name: "ANY", group: "List Quantifier", desc: "True if at least one list element satisfies the predicate.", snippet: "RETURN any(x IN [1, 3, 4] WHERE x % 2 = 0) AS has_even", readOnly: true },
    { kind: "keyword", name: "NONE", group: "List Quantifier", desc: "True if zero list elements satisfy the predicate.", snippet: "RETURN none(x IN [1, 3, 5] WHERE x % 2 = 0) AS no_evens", readOnly: true },
    { kind: "keyword", name: "SINGLE", group: "List Quantifier", desc: "True if exactly one list element satisfies the predicate.", snippet: "RETURN single(x IN [1, 2, 3] WHERE x = 2) AS exactly_one", readOnly: true },
    { kind: "keyword", name: "REDUCE", group: "List Fold", desc: "Fold a list left-to-right: REDUCE(acc = init, x IN list | expr).", snippet: "RETURN reduce(total = 0, x IN range(1, 10) | total + x) AS sum_1_to_10", readOnly: true },
    { kind: "keyword", name: "SHORTESTPATH", group: "Path Search", desc: "BFS single shortest path between two bound endpoints.", snippet: "MATCH p = shortestPath((a:Person {name: 'Ada Lovelace'})-[:KNOWS*1..6]-(b:Person {name: 'Christopher Nolan'})) RETURN p", readOnly: true },
    { kind: "keyword", name: "ALLSHORTESTPATHS", group: "Path Search", desc: "BFS returning every minimum-length path between endpoints.", snippet: "MATCH (a:Person {name: 'Ada Lovelace'}), (b:Person {name: 'Christopher Nolan'}), p = allShortestPaths((a)-[:KNOWS*1..5]-(b)) RETURN length(p) AS hops, [n IN nodes(p) | n.name] AS path", readOnly: true },
    { kind: "keyword", name: "EXPLAIN", group: "Diagnostics", desc: "Compile and display the physical query plan without executing mutations.", snippet: "EXPLAIN MATCH (p:Person {name: 'Ada Lovelace'}) RETURN p", readOnly: true },
    { kind: "keyword", name: "PROFILE", group: "Diagnostics", desc: "Execute query and capture per-operator [rows=N, elapsed_us=T] metrics.", snippet: "PROFILE MATCH (p:Person)-[:BASED_IN]->(c:City) RETURN c.name, count(p) AS people", readOnly: true },
    { kind: "keyword", name: "INDEX", group: "Index DDL", desc: "Create or drop a secondary equality index: CREATE INDEX FOR (n:L) ON (n.p).", snippet: "CREATE INDEX IF NOT EXISTS FOR (p:Person) ON (p.name)", readOnly: false },
    { kind: "keyword", name: "DROP", group: "Index DDL", desc: "Drop an existing secondary property index.", snippet: "DROP INDEX IF EXISTS FOR (p:Person) ON (p.name)", readOnly: false },
    { kind: "keyword", name: "FOR", group: "Index DDL", desc: "Specifies the node pattern target in CREATE/DROP INDEX.", snippet: "CREATE INDEX IF NOT EXISTS FOR (c:City) ON (c.name)", readOnly: false },
    { kind: "keyword", name: "IF", group: "Index DDL", desc: "Conditional DDL guard (IF NOT EXISTS / IF EXISTS).", snippet: "DROP INDEX IF EXISTS FOR (c:City) ON (c.name)", readOnly: false },
    { kind: "keyword", name: "SHOW", group: "Introspection", desc: "Inspect live schema metadata: SHOW INDEXES | CONSTRAINTS | LABELS | RELATIONSHIP TYPES.", snippet: "SHOW LABELS", readOnly: true },
    { kind: "keyword", name: "INDEXES", group: "Introspection", desc: "List all active secondary property indexes (SHOW INDEXES).", snippet: "SHOW INDEXES", readOnly: true },
    { kind: "keyword", name: "LABELS", group: "Introspection", desc: "List all live node labels and counts (SHOW LABELS).", snippet: "SHOW LABELS", readOnly: true },
    { kind: "keyword", name: "RELATIONSHIP", group: "Introspection", desc: "Used in SHOW RELATIONSHIP TYPES.", snippet: "SHOW RELATIONSHIP TYPES", readOnly: true },
    { kind: "keyword", name: "TYPES", group: "Introspection", desc: "List all live relationship types and counts (SHOW RELATIONSHIP TYPES).", snippet: "SHOW RELATIONSHIP TYPES", readOnly: true },
    { kind: "keyword", name: "YIELD", group: "Procedure", desc: "Project output columns from a CALL procedure (YIELD col [AS alias] or YIELD *).", snippet: "CALL algo.pageRank(null, null, 20, 0.85) YIELD node, score RETURN node.name, score ORDER BY score DESC LIMIT 5", readOnly: true },
    { kind: "keyword", name: "RANGE", group: "Index DDL", desc: "Create or drop an ordered B-tree range index (CREATE/DROP RANGE INDEX).", snippet: "CREATE RANGE INDEX IF NOT EXISTS FOR (p:Person) ON (p.score)", readOnly: false },
    { kind: "keyword", name: "CONSTRAINT", group: "Constraint DDL", desc: "Create or drop a uniqueness constraint (CREATE/DROP CONSTRAINT FOR (n:L) REQUIRE n.p IS UNIQUE).", snippet: "CREATE CONSTRAINT IF NOT EXISTS FOR (p:Person) REQUIRE p.name IS UNIQUE", readOnly: false },
    { kind: "keyword", name: "CONSTRAINTS", group: "Introspection", desc: "List all active uniqueness constraints (SHOW CONSTRAINTS).", snippet: "SHOW CONSTRAINTS", readOnly: true },
    { kind: "keyword", name: "REQUIRE", group: "Constraint DDL", desc: "Specifies the target property in CREATE/DROP CONSTRAINT.", snippet: "CREATE CONSTRAINT IF NOT EXISTS FOR (c:City) REQUIRE c.name IS UNIQUE", readOnly: false },
    { kind: "keyword", name: "UNIQUE", group: "Constraint DDL", desc: "Enforces O(1) uniqueness for non-null property values (IS UNIQUE).", snippet: "DROP CONSTRAINT IF EXISTS FOR (c:City) REQUIRE c.name IS UNIQUE", readOnly: false },
    { kind: "keyword", name: "BEGIN", group: "Transaction", desc: "Starts an explicit ACID transaction with undo logging and deferred WAL writes.", snippet: "BEGIN;\nCREATE (tmp:Note {title: 'tx'});\nROLLBACK", readOnly: false },
    { kind: "keyword", name: "COMMIT", group: "Transaction", desc: "Atomically flushes all deferred transaction mutations to WAL and clears the undo log.", snippet: "BEGIN;\nCREATE (n:Note {title: 'committed'});\nCOMMIT", readOnly: false },
    { kind: "keyword", name: "ROLLBACK", group: "Transaction", desc: "Reverts all mutations in the active transaction and writes zero WAL bytes.", snippet: "BEGIN;\nCREATE (tmp:Note {title: 'reverted'});\nROLLBACK", readOnly: false },
    { kind: "keyword", name: "TRANSACTION", group: "Transaction", desc: "Optional keyword accepted after BEGIN, COMMIT, or ROLLBACK.", snippet: "BEGIN TRANSACTION;\nROLLBACK TRANSACTION", readOnly: false },

    // --- 11 Aggregations ---
    { kind: "aggregation", name: "COUNT(*)", group: "Aggregate", desc: "Counts all rows in each group including nulls.", snippet: "MATCH (p:Person) RETURN count(*) AS total_people", readOnly: true },
    { kind: "aggregation", name: "COUNT([DISTINCT] expr)", group: "Aggregate", desc: "Counts non-null evaluations of expr per group.", snippet: "MATCH (p:Person)-[:BASED_IN]->(c:City) RETURN c.name, count(p) AS people ORDER BY people DESC", readOnly: true },
    { kind: "aggregation", name: "SUM([DISTINCT] expr)", group: "Aggregate", desc: "Sums numeric non-null values per group.", snippet: "MATCH (t:Technology) RETURN sum(t.stars) AS total_stars", readOnly: true },
    { kind: "aggregation", name: "AVG([DISTINCT] expr)", group: "Aggregate", desc: "Arithmetic mean of numeric non-null values.", snippet: "MATCH (p:Person) RETURN round(avg(p.score), 2) AS avg_score", readOnly: true },
    { kind: "aggregation", name: "MIN(expr)", group: "Aggregate", desc: "Minimum non-null value in the group.", snippet: "MATCH (m:Movie) RETURN min(m.released) AS earliest_year", readOnly: true },
    { kind: "aggregation", name: "MAX(expr)", group: "Aggregate", desc: "Maximum non-null value in the group.", snippet: "MATCH (m:Movie) RETURN max(m.rating) AS top_rating", readOnly: true },
    { kind: "aggregation", name: "COLLECT([DISTINCT] expr)", group: "Aggregate", desc: "Collects non-null values into a list per group.", snippet: "MATCH (p:Person)-[:BASED_IN]->(c:City) RETURN c.name, collect(p.name) AS residents", readOnly: true },
    { kind: "aggregation", name: "stDev([DISTINCT] expr)", group: "Statistics", desc: "Sample standard deviation (n - 1 denominator, Welford algorithm).", snippet: "MATCH (p:Person) RETURN round(stDev(p.score), 3) AS sample_sd", readOnly: true },
    { kind: "aggregation", name: "stDevP([DISTINCT] expr)", group: "Statistics", desc: "Population standard deviation (n denominator).", snippet: "MATCH (p:Person) RETURN round(stDevP(p.score), 3) AS pop_sd", readOnly: true },
    { kind: "aggregation", name: "percentileDisc([DISTINCT] expr, p)", group: "Statistics", desc: "Nearest-rank discrete percentile for p in [0.0, 1.0].", snippet: "MATCH (p:Person) RETURN percentileDisc(p.score, 0.5) AS median_disc, percentileDisc(p.score, 0.9) AS p90", readOnly: true },
    { kind: "aggregation", name: "percentileCont([DISTINCT] expr, p)", group: "Statistics", desc: "Linearly interpolated continuous percentile for p in [0.0, 1.0].", snippet: "MATCH (p:Person) RETURN percentileCont(p.score, 0.5) AS median_cont", readOnly: true },

    // --- 57 Built-in Functions ---
    // Entity & Metadata (6)
    { kind: "function", name: "id(entity)", group: "Entity", desc: "Returns the dense u64 numeric ID of a node or relationship.", snippet: "MATCH (p:Person) RETURN id(p) AS id, p.name LIMIT 8", readOnly: true },
    { kind: "function", name: "elementId(entity)", group: "Entity", desc: "Returns canonical string element identifier ('node:N' or 'rel:N').", snippet: "MATCH (p:Person) RETURN elementId(p) AS eid, p.name LIMIT 5", readOnly: true },
    { kind: "function", name: "labels(node)", group: "Entity", desc: "Returns the list of labels on a node.", snippet: "MATCH (n) RETURN DISTINCT labels(n) AS lbls", readOnly: true },
    { kind: "function", name: "type(rel)", group: "Entity", desc: "Returns the relationship type string of an edge.", snippet: "MATCH ()-[r]->() RETURN DISTINCT type(r) AS rel_type", readOnly: true },
    { kind: "function", name: "keys(entityOrMap)", group: "Entity", desc: "Returns property key names of a node, edge, or map.", snippet: "MATCH (p:Person {name: 'Ada Lovelace'}) RETURN keys(p) AS prop_keys", readOnly: true },
    { kind: "function", name: "properties(entityOrMap)", group: "Entity", desc: "Returns a map of all properties on a node, edge, or map.", snippet: "MATCH (p:Person {name: 'Ada Lovelace'}) RETURN properties(p) AS props", readOnly: true },
    // Size & Path (7)
    { kind: "function", name: "size(listOrStringOrPath)", group: "Size & Path", desc: "Returns length of a list, character count of a string, or hops of a path.", snippet: "MATCH (p:Person) RETURN p.name, size(p.name) AS chars ORDER BY chars DESC LIMIT 6", readOnly: true },
    { kind: "function", name: "isEmpty(listOrStrOrMap)", group: "Size & Path", desc: "Returns true if a list, string, or map has zero elements.", snippet: "RETURN isEmpty([]) AS empty_list, isEmpty('') AS empty_str, isEmpty({}) AS empty_map", readOnly: true },
    { kind: "function", name: "length(path)", group: "Size & Path", desc: "Returns the number of relationships in a path.", snippet: "MATCH p = (a:Person {name: 'Ada Lovelace'})-[:KNOWS*1..2]->(b:Person) RETURN b.name, length(p) AS hops", readOnly: true },
    { kind: "function", name: "nodes(path)", group: "Size & Path", desc: "Returns the ordered list of nodes along a path.", snippet: "MATCH p = shortestPath((a:Person {name: 'Ada Lovelace'})-[:KNOWS*1..6]-(b:Person {name: 'Christopher Nolan'})) RETURN [n IN nodes(p) | n.name] AS stops", readOnly: true },
    { kind: "function", name: "relationships(path)", group: "Size & Path", desc: "Returns the ordered list of edges along a path.", snippet: "MATCH p = shortestPath((a:Person {name: 'Ada Lovelace'})-[:KNOWS*1..6]-(b:Person {name: 'Christopher Nolan'})) RETURN [r IN relationships(p) | type(r)] AS rels", readOnly: true },
    { kind: "function", name: "startNode(rel)", group: "Size & Path", desc: "Returns the source node of a directed relationship.", snippet: "MATCH ()-[r:DIRECTED]->() RETURN startNode(r).name AS director, endNode(r).title AS movie", readOnly: true },
    { kind: "function", name: "endNode(rel)", group: "Size & Path", desc: "Returns the destination node of a directed relationship.", snippet: "MATCH ()-[r:BUILT]->() RETURN startNode(r).name AS builder, endNode(r).name AS tech", readOnly: true },
    // List & Utility (6)
    { kind: "function", name: "head(list)", group: "List", desc: "Returns the first element of a list, or null if empty.", snippet: "RETURN head(['Rust', 'Cypher', 'LLVM']) AS first", readOnly: true },
    { kind: "function", name: "last(list)", group: "List", desc: "Returns the final element of a list, or null if empty.", snippet: "RETURN last(['Rust', 'Cypher', 'LLVM']) AS final", readOnly: true },
    { kind: "function", name: "tail(list)", group: "List", desc: "Returns all elements except the first.", snippet: "RETURN tail([10, 20, 30, 40]) AS rest", readOnly: true },
    { kind: "function", name: "range(start, end [, step])", group: "List", desc: "Generates an inclusive integer list from start to end.", snippet: "RETURN range(0, 10, 2) AS evens", readOnly: true },
    { kind: "function", name: "reverse(listOrString)", group: "List", desc: "Reverses a list or Unicode string.", snippet: "RETURN reverse([1, 2, 3]) AS rev_list, reverse('Cypher') AS rev_str", readOnly: true },
    { kind: "function", name: "coalesce(a, b, ...)", group: "Utility", desc: "Returns the first non-null argument.", snippet: "MATCH (p:Person) OPTIONAL MATCH (p)-[:DIRECTED]->(m:Movie) RETURN p.name, coalesce(m.title, 'None') AS film LIMIT 10", readOnly: true },
    // Type Conversion (8)
    { kind: "function", name: "toInteger(val)", group: "Conversion", desc: "Converts number, bool, or numeric string to Integer (errors on unsupported types).", snippet: "RETURN toInteger('42') AS i, toInteger(9.8) AS trunc", readOnly: true },
    { kind: "function", name: "toIntegerOrNull(val)", group: "Conversion", desc: "Safely converts any value to Integer, returning null instead of error.", snippet: "RETURN toIntegerOrNull('123') AS ok, toIntegerOrNull('abc') AS bad", readOnly: true },
    { kind: "function", name: "toFloat(val)", group: "Conversion", desc: "Converts Integer or numeric string to Float.", snippet: "RETURN toFloat('3.14159') AS f, toFloat(7) AS from_int", readOnly: true },
    { kind: "function", name: "toFloatOrNull(val)", group: "Conversion", desc: "Safely converts any value to Float, returning null on failure.", snippet: "RETURN toFloatOrNull('98.5') AS ok, toFloatOrNull(true) AS bad", readOnly: true },
    { kind: "function", name: "toString(val)", group: "Conversion", desc: "Converts scalar int, float, bool, or string to String.", snippet: "MATCH (m:Movie) RETURN m.title + ' (' + toString(m.released) + ')' AS label", readOnly: true },
    { kind: "function", name: "toStringOrNull(val)", group: "Conversion", desc: "Safely converts scalar int, float, bool, or string to String, returning null otherwise.", snippet: "RETURN toStringOrNull(42) AS ok, toStringOrNull([1, 2]) AS bad", readOnly: true },
    { kind: "function", name: "toBoolean(val)", group: "Conversion", desc: "Converts bool, int, or 'true'/'false' string to Boolean.", snippet: "RETURN toBoolean('true') AS t, toBoolean('false') AS f", readOnly: true },
    { kind: "function", name: "toBooleanOrNull(val)", group: "Conversion", desc: "Safely converts any value to Boolean, returning null on failure.", snippet: "RETURN toBooleanOrNull('TRUE') AS ok, toBooleanOrNull('maybe') AS bad", readOnly: true },
    // String (10)
    { kind: "function", name: "toLower(str)", group: "String", desc: "Converts string to lowercase.", snippet: "MATCH (c:City) RETURN toLower(c.name) AS lower_city", readOnly: true },
    { kind: "function", name: "toUpper(str)", group: "String", desc: "Converts string to uppercase.", snippet: "MATCH (c:City) RETURN toUpper(c.country) AS upper_country", readOnly: true },
    { kind: "function", name: "trim(str)", group: "String", desc: "Strips leading and trailing whitespace.", snippet: "RETURN trim('  Rust Graph DB  ') AS trimmed", readOnly: true },
    { kind: "function", name: "ltrim(str)", group: "String", desc: "Strips leading whitespace.", snippet: "RETURN ltrim('   leading') AS out", readOnly: true },
    { kind: "function", name: "rtrim(str)", group: "String", desc: "Strips trailing whitespace.", snippet: "RETURN rtrim('trailing   ') AS out", readOnly: true },
    { kind: "function", name: "replace(str, search, repl)", group: "String", desc: "Replaces all occurrences of search with repl.", snippet: "RETURN replace('Rust Graph DB', ' ', '_') AS slug", readOnly: true },
    { kind: "function", name: "split(str, delim)", group: "String", desc: "Splits a string into a list by delimiter.", snippet: "MATCH (p:Person) RETURN split(p.name, ' ') AS parts LIMIT 6", readOnly: true },
    { kind: "function", name: "substring(str, start [, len])", group: "String", desc: "Extracts Unicode substring starting at 0-based index.", snippet: "RETURN substring('RustGraphDB', 4, 5) AS mid", readOnly: true },
    { kind: "function", name: "left(str, len)", group: "String", desc: "Returns the leftmost len characters of a string.", snippet: "RETURN left('RustGraphDB', 4) AS prefix", readOnly: true },
    { kind: "function", name: "right(str, len)", group: "String", desc: "Returns the rightmost len characters of a string.", snippet: "RETURN right('RustGraphDB', 7) AS suffix", readOnly: true },
    // Math & Time (15)
    { kind: "function", name: "abs(num)", group: "Math", desc: "Returns the absolute value of a number.", snippet: "RETURN abs(-42) AS pos_int, abs(-3.5) AS pos_flt", readOnly: true },
    { kind: "function", name: "ceil(num)", group: "Math", desc: "Smallest integer >= num as Float.", snippet: "RETURN ceil(3.14) AS c", readOnly: true },
    { kind: "function", name: "floor(num)", group: "Math", desc: "Largest integer <= num as Float.", snippet: "RETURN floor(3.99) AS f", readOnly: true },
    { kind: "function", name: "round(num [, precision])", group: "Math", desc: "Rounds a number to nearest integer or decimal precision.", snippet: "RETURN round(pi(), 4) AS pi4", readOnly: true },
    { kind: "function", name: "sqrt(num)", group: "Math", desc: "Square root of a number.", snippet: "RETURN sqrt(144) AS root", readOnly: true },
    { kind: "function", name: "sign(num)", group: "Math", desc: "Signum (-1, 0, or 1) of a number.", snippet: "RETURN sign(-7) AS neg, sign(0) AS z, sign(9.2) AS pos", readOnly: true },
    { kind: "function", name: "e()", group: "Math", desc: "Returns Euler's constant e (~2.71828).", snippet: "RETURN round(e(), 6) AS euler", readOnly: true },
    { kind: "function", name: "pi()", group: "Math", desc: "Returns mathematical constant pi (~3.14159).", snippet: "RETURN round(pi(), 6) AS pi_val", readOnly: true },
    { kind: "function", name: "log(num)", group: "Math", desc: "Natural logarithm ln(num).", snippet: "RETURN round(log(e()), 6) AS ln_e", readOnly: true },
    { kind: "function", name: "log10(num)", group: "Math", desc: "Base-10 logarithm log10(num).", snippet: "RETURN log10(1000) AS l10", readOnly: true },
    { kind: "function", name: "exp(num)", group: "Math", desc: "Exponential function e^num.", snippet: "RETURN round(exp(1), 6) AS exp1", readOnly: true },
    { kind: "function", name: "sin(num)", group: "Math", desc: "Sine of angle in radians.", snippet: "RETURN round(sin(pi() / 2), 6) AS sin_half_pi", readOnly: true },
    { kind: "function", name: "cos(num)", group: "Math", desc: "Cosine of angle in radians.", snippet: "RETURN round(cos(0), 6) AS cos_zero", readOnly: true },
    { kind: "function", name: "tan(num)", group: "Math", desc: "Tangent of angle in radians.", snippet: "RETURN round(tan(pi() / 4), 6) AS tan_quarter_pi", readOnly: true },
    { kind: "function", name: "timestamp()", group: "Time", desc: "Current Unix epoch time in milliseconds.", snippet: "RETURN timestamp() AS now_ms", readOnly: true },
    { kind: "function", name: "randomUUID()", group: "Utility", desc: "Generates an RFC-4122 version-4 UUID string.", snippet: "RETURN randomUUID() AS uuid", readOnly: true },
    { kind: "function", name: "date([isoString])", group: "Time", desc: "Returns today's UTC ISO-8601 date (YYYY-MM-DD) or validates a Gregorian date string.", snippet: "RETURN date() AS today, date('2026-11-29') AS parsed", readOnly: true },
    // Vector Similarity (3)
    { kind: "function", name: "cosineSimilarity(v1, v2)", group: "Vector", desc: "Cosine similarity between two equal-length numeric vectors (returns 0.0 for zero vectors).", snippet: "RETURN round(cosineSimilarity([1.0, 0.0], [0.8, 0.6]), 4) AS cos_sim", readOnly: true },
    { kind: "function", name: "euclideanDistance(v1, v2)", group: "Vector", desc: "Euclidean (L2) distance between two equal-length numeric vectors.", snippet: "RETURN euclideanDistance([0, 0], [3, 4]) AS l2_dist", readOnly: true },
    { kind: "function", name: "dotProduct(v1, v2)", group: "Vector", desc: "Inner (dot) product of two equal-length numeric vectors.", snippet: "RETURN dotProduct([1, 2, 3], [4, 5, 6]) AS dot", readOnly: true },

    // --- 11 Built-in CALL Procedures ---
    { kind: "procedure", name: "algo.pageRank([label, relType, iters, damping])", group: "Graph Algorithm", desc: "Iterative PageRank centrality with dangling-node conservation. Yields: node, score.", snippet: "CALL algo.pageRank(null, null, 20, 0.85) YIELD node, score RETURN node, score ORDER BY score DESC", readOnly: true },
    { kind: "procedure", name: "algo.connectedComponents([label, relType])", group: "Graph Algorithm", desc: "Weakly connected components via union-find with deterministic 0..k cluster IDs. Yields: node, componentId.", snippet: "CALL algo.connectedComponents() YIELD node, componentId RETURN node, componentId ORDER BY componentId", readOnly: true },
    { kind: "procedure", name: "algo.dijkstra(src, dst [, weight, rel, dir])", group: "Graph Algorithm", desc: "Minimum-cost weighted shortest path via Dijkstra's algorithm. Yields: path, totalCost.", snippet: "MATCH (a:Person {name: 'Ada Lovelace'}), (b:Person {name: 'Christopher Nolan'}) CALL algo.dijkstra(a, b, 'weight', 'KNOWS', 'BOTH') YIELD path, totalCost RETURN path, totalCost", readOnly: true },
    { kind: "procedure", name: "algo.triangleCount([label, relType])", group: "Graph Algorithm", desc: "Counts undirected triangles per node via degree-oriented intersection. Yields: node, triangles.", snippet: "CALL algo.triangleCount() YIELD node, triangles WHERE triangles > 0 RETURN node, triangles ORDER BY triangles DESC", readOnly: true },
    { kind: "procedure", name: "algo.degree([label, direction])", group: "Graph Algorithm", desc: "Computes incoming, outgoing, and total degree per node. Yields: node, inDegree, outDegree, totalDegree.", snippet: "CALL algo.degree('Person', 'BOTH') YIELD node, inDegree, outDegree, totalDegree RETURN node.name, inDegree, outDegree, totalDegree ORDER BY totalDegree DESC", readOnly: true },
    { kind: "procedure", name: "algo.knn(label, embeddingProp, queryVec, k [, metric])", group: "Graph Algorithm", desc: "Exact top-k nearest neighbors over numeric list embeddings ('cosine' or 'euclidean'). Yields: node, score.", snippet: "CALL algo.knn('Doc', 'embedding', [1.0, 0.0, 0.0], 5, 'cosine') YIELD node, score RETURN node, score", readOnly: true },
    { kind: "procedure", name: "db.stats()", group: "Introspection", desc: "Live store node, edge, label, relationship type, index, range index, and constraint counts.", snippet: "CALL db.stats() YIELD *", readOnly: true },
    { kind: "procedure", name: "db.labels()", group: "Introspection", desc: "Lists all live node labels with counts. Yields: label, count.", snippet: "CALL db.labels() YIELD label, count RETURN label, count ORDER BY count DESC", readOnly: true },
    { kind: "procedure", name: "db.relationshipTypes()", group: "Introspection", desc: "Lists all live relationship types with counts. Yields: relationshipType, count.", snippet: "CALL db.relationshipTypes() YIELD relationshipType, count RETURN relationshipType, count ORDER BY count DESC", readOnly: true },
    { kind: "procedure", name: "db.indexes()", group: "Introspection", desc: "Lists all active EXACT and RANGE secondary property indexes. Yields: label, property, type.", snippet: "CALL db.indexes() YIELD label, property, type RETURN label, property, type", readOnly: true },
    { kind: "procedure", name: "db.constraints()", group: "Introspection", desc: "Lists all active UNIQUE constraints. Yields: label, property, type.", snippet: "CALL db.constraints() YIELD label, property, type RETURN label, property, type", readOnly: true },
  ];

  // --- Scenario display metadata for Benchmarks view (28 scenarios) ---
  const SCENARIO_META = {
    write_single_node: { name: "Single Node Write", category: "Writes" },
    write_single_edge: { name: "Single Edge Write", category: "Writes" },
    write_batch_nodes_10k: { name: "Batch Node Write (10k)", category: "Writes" },
    write_batch_edges_10k: { name: "Batch Edge Write (61.2k)", category: "Writes" },
    write_batch_nodes_100k: { name: "Batch Node Write (100k)", category: "Writes" },
    write_batch_edges_100k: { name: "Batch Edge Write (612.2k)", category: "Writes" },
    property_set_node: { name: "Property SET (Node)", category: "Updates & Deletes" },
    delete_node_detach: { name: "DETACH DELETE (Node)", category: "Updates & Deletes" },
    query_1hop_traversal: { name: "1-Hop Traversal (10k graph)", category: "Traversal & Query" },
    query_2hop_traversal: { name: "2-Hop Traversal (10k graph)", category: "Traversal & Query" },
    query_3hop_traversal: { name: "3-Hop Traversal (10k graph)", category: "Traversal & Query" },
    query_filtered_where: { name: "Filtered MATCH WHERE (10k graph)", category: "Traversal & Query" },
    query_range_index_seek: { name: "Range Index Seek age 55..=58 (10k graph)", category: "Traversal & Query" },
    query_prepared_1hop: { name: "Prepared 1-Hop Traversal (10k graph)", category: "Traversal & Query", neo4jNote: "N/A (embedded prepared API)" },
    query_optional_match: { name: "OPTIONAL MATCH + COALESCE (10k graph)", category: "Cypher Advanced" },
    query_with_aggregation: { name: "WITH + Aggregation (10k graph)", category: "Cypher Advanced" },
    query_unwind_case: { name: "UNWIND + CASE (200 items, LIMIT 50)", category: "Cypher Advanced" },
    query_shortest_path: { name: "shortestPath BFS 1..5 (10k graph)", category: "Cypher Advanced" },
    query_merge_upsert: { name: "MERGE Upsert ON CREATE/MATCH (10k graph)", category: "Cypher Advanced" },
    query_all_shortest_paths: { name: "allShortestPaths BFS 1..4 (10k graph)", category: "Cypher Advanced" },
    query_reduce_map_projection: { name: "REDUCE + Map Projection (10k graph)", category: "Cypher Advanced" },
    algo_pagerank_10k: { name: "PageRank 10 iters (10k graph)", category: "Graph Algorithms", neo4jNote: "N/A (Neo4j CE has no GDS)" },
    algo_connected_components_10k: { name: "Connected Components (10k graph)", category: "Graph Algorithms", neo4jNote: "N/A (Neo4j CE has no GDS)" },
    wal_single_fsync_on: { name: "WAL Single Write (fsync=on)", category: "WAL Durability" },
    wal_single_fsync_off: { name: "WAL Single Write (fsync=off)", category: "WAL Durability" },
    wal_batch_10k_fsync_on: { name: "WAL Batch 10k Nodes (fsync=on)", category: "WAL Durability" },
    wal_batch_10k_fsync_off: { name: "WAL Batch 10k Nodes (fsync=off)", category: "WAL Durability" },
    wal_compaction_10k: { name: "WAL Compaction (10k -> 2k live)", category: "WAL Durability" },
  };
  const CATEGORY_ORDER = [
    "Writes",
    "Updates & Deletes",
    "Traversal & Query",
    "Cypher Advanced",
    "Graph Algorithms",
    "WAL Durability",
  ];

  // =========================================================================
  // Force-Directed HiDPI HTML5 Canvas Graph Renderer
  // =========================================================================
  class GraphViewport {
    constructor(canvas, onSelect, onNodeDblClick) {
      this.canvas = canvas;
      this.ctx = canvas.getContext("2d");
      this.onSelect = onSelect;
      this.onNodeDblClick = onNodeDblClick;

      this.nodes = [];
      this.edges = [];
      this.nodeById = new Map();

      this.width = 800;
      this.height = 500;
      this.dpr = window.devicePixelRatio || 1;

      this.camX = 0;
      this.camY = 0;
      this.scale = 1;

      this.physicsRunning = true;
      this.energy = 0;
      this.rafId = null;

      this.selected = null; // { kind: 'node'|'edge', data }
      this.hovered = null;
      this.overlay = null; // { kind: 'pagerank'|'community'|'triangles'|'path', ... }

      this.dragMode = null; // 'node' | 'pan' | null
      this.dragNode = null;
      this.dragMoved = false;
      this.lastClientX = 0;
      this.lastClientY = 0;

      this.nodeRadius = 22;

      this._bindEvents();
      this.resize();
    }

    setAnalyticsOverlay(overlay) {
      this.overlay = overlay || null;
      this.render();
    }

    _nodeRadius(node) {
      if (this.overlay && node) {
        if (
          (this.overlay.kind === "pagerank" || this.overlay.kind === "triangles") &&
          this.overlay.radii &&
          this.overlay.radii.has(node.id)
        ) {
          return this.overlay.radii.get(node.id);
        }
        if (
          this.overlay.kind === "path" &&
          this.overlay.pathNodeIds &&
          this.overlay.pathNodeIds.has(node.id)
        ) {
          return this.nodeRadius + 3;
        }
      }
      return this.nodeRadius;
    }

    _nodeFillColor(node) {
      if (this.overlay && node) {
        if (
          (this.overlay.kind === "community" || this.overlay.kind === "triangles") &&
          this.overlay.colors &&
          this.overlay.colors.has(node.id)
        ) {
          return this.overlay.colors.get(node.id);
        }
      }
      return node.color;
    }

    resize() {
      const parent = this.canvas.parentElement;
      if (!parent) return;
      const rect = parent.getBoundingClientRect();
      if (rect.width < 10 || rect.height < 10) return;
      this.width = rect.width;
      this.height = rect.height;
      this.dpr = window.devicePixelRatio || 1;
      this.canvas.width = Math.round(this.width * this.dpr);
      this.canvas.height = Math.round(this.height * this.dpr);
      this.render();
    }

    setGraph(graphPayload) {
      const prevPositions = new Map();
      for (const n of this.nodes) {
        prevPositions.set(n.id, { x: n.x, y: n.y });
      }

      const rawNodes = (graphPayload && graphPayload.nodes) ? graphPayload.nodes : [];
      const rawEdges = (graphPayload && graphPayload.edges) ? graphPayload.edges : [];

      const count = rawNodes.length;
      const ringRadius = Math.max(125, Math.sqrt(Math.max(count, 1)) * 66);

      this.nodes = rawNodes.map((n, idx) => {
        const old = prevPositions.get(n.id);
        const angle = (idx / Math.max(count, 1)) * Math.PI * 2;
        const jitter = ((idx * 37) % 19) - 9;
        return {
          ...n,
          x: old ? old.x : Math.cos(angle) * ringRadius + jitter,
          y: old ? old.y : Math.sin(angle) * ringRadius - jitter,
          vx: 0,
          vy: 0,
          color: colorForLabel(n.labels && n.labels[0]),
          displayTitle: nodeDisplayTitle(n),
        };
      });

      this.nodeById = new Map();
      for (const n of this.nodes) {
        this.nodeById.set(n.id, n);
      }

      this._rebuildEdges(rawEdges);

      this.selected = null;
      this.hovered = null;
      if (this.onSelect) this.onSelect(null);

      // Warm-run physics steps synchronously so initial layout looks immediately balanced.
      this.reheat(1.0);
      if (this.nodes.length > 0 && prevPositions.size === 0) {
        for (let i = 0; i < 55; i += 1) {
          this._stepPhysics();
        }
      }
      this.fitView();
      this._ensureLoop();
    }

    _rebuildEdges(rawEdges) {
      // Compute parallel edge curvature offsets so multi-edges never overlap.
      const pairGroups = new Map();
      const filteredEdges = rawEdges.filter((e) => this.nodeById.has(e.src) && this.nodeById.has(e.dst));
      for (const e of filteredEdges) {
        const key = e.src === e.dst
          ? `self:${e.src}`
          : `${Math.min(e.src, e.dst)}:${Math.max(e.src, e.dst)}`;
        if (!pairGroups.has(key)) pairGroups.set(key, []);
        pairGroups.get(key).push(e);
      }

      this.edges = filteredEdges.map((e) => {
        const key = e.src === e.dst
          ? `self:${e.src}`
          : `${Math.min(e.src, e.dst)}:${Math.max(e.src, e.dst)}`;
        const group = pairGroups.get(key) || [e];
        const idx = group.indexOf(e);
        const total = group.length;

        let curveOffset = 0;
        if (e.src === e.dst) {
          curveOffset = 38 + idx * 24;
        } else if (total > 1) {
          const step = 36;
          const centered = idx - (total - 1) / 2;
          // Keep orientation consistent relative to canonical pair order
          const sign = e.src < e.dst ? 1 : -1;
          curveOffset = centered * step * sign;
        }

        return {
          ...e,
          curveOffset,
        };
      });
    }

    mergeGraph(graphPayload, anchorNodeId = null) {
      const incomingNodes = (graphPayload && graphPayload.nodes) ? graphPayload.nodes : [];
      const incomingEdges = (graphPayload && graphPayload.edges) ? graphPayload.edges : [];

      const anchor = anchorNodeId !== null ? this.nodeById.get(anchorNodeId) : null;
      const newNodes = [];
      let addedNodes = 0;

      for (const raw of incomingNodes) {
        const existing = this.nodeById.get(raw.id);
        if (existing) {
          existing.labels = raw.labels || [];
          existing.properties = raw.properties || {};
          existing.color = colorForLabel(existing.labels[0]);
          existing.displayTitle = nodeDisplayTitle(existing);
        } else {
          newNodes.push(raw);
        }
      }

      const spawnRadius = anchor ? 155 : Math.max(135, Math.sqrt(Math.max(this.nodes.length + newNodes.length, 1)) * 60);
      const cx = anchor ? anchor.x : 0;
      const cy = anchor ? anchor.y : 0;
      const baseAngle = Math.random() * Math.PI * 2;

      newNodes.forEach((raw, idx) => {
        const angle = baseAngle + (idx / Math.max(newNodes.length, 1)) * Math.PI * 2;
        const jitter = ((idx * 29) % 17) - 8;
        const nodeObj = {
          ...raw,
          x: cx + Math.cos(angle) * spawnRadius + jitter,
          y: cy + Math.sin(angle) * spawnRadius - jitter,
          vx: 0,
          vy: 0,
          color: colorForLabel(raw.labels && raw.labels[0]),
          displayTitle: nodeDisplayTitle(raw),
        };
        this.nodes.push(nodeObj);
        this.nodeById.set(nodeObj.id, nodeObj);
        addedNodes += 1;
      });

      const edgeMap = new Map();
      for (const e of this.edges) {
        edgeMap.set(e.id, e);
      }
      let addedEdges = 0;
      for (const raw of incomingEdges) {
        if (!this.nodeById.has(raw.src) || !this.nodeById.has(raw.dst)) continue;
        if (!edgeMap.has(raw.id)) {
          addedEdges += 1;
        }
        edgeMap.set(raw.id, raw);
      }

      this._rebuildEdges(Array.from(edgeMap.values()));

      // Refresh selection pointer if currently selected item was updated
      if (this.selected) {
        if (this.selected.kind === "node") {
          const updated = this.nodeById.get(this.selected.data.id);
          this.selected = updated ? { kind: "node", data: updated } : null;
        } else {
          const updated = this.edges.find((e) => e.id === this.selected.data.id);
          this.selected = updated ? { kind: "edge", data: updated } : null;
        }
      }

      if (addedNodes > 0 || addedEdges > 0) {
        this.reheat(0.5);
      } else {
        this.render();
      }
      return {
        addedNodes,
        addedEdges,
        totalNodes: this.nodes.length,
        totalEdges: this.edges.length,
      };
    }

    updateNodeData(nodeDto) {
      const existing = this.nodeById.get(nodeDto.id);
      if (!existing) return null;
      existing.labels = nodeDto.labels || [];
      existing.properties = nodeDto.properties || {};
      existing.color = colorForLabel(existing.labels[0]);
      existing.displayTitle = nodeDisplayTitle(existing);
      if (this.selected && this.selected.kind === "node" && this.selected.data.id === existing.id) {
        this.selected = { kind: "node", data: existing };
      }
      this.render();
      return existing;
    }

    updateEdgeData(edgeDto) {
      const idx = this.edges.findIndex((e) => e.id === edgeDto.id);
      if (idx < 0) return null;
      const updated = {
        ...this.edges[idx],
        rel_type: edgeDto.rel_type,
        properties: edgeDto.properties || {},
      };
      this.edges[idx] = updated;
      if (this.selected && this.selected.kind === "edge" && this.selected.data.id === updated.id) {
        this.selected = { kind: "edge", data: updated };
      }
      this.render();
      return updated;
    }

    removeNodeById(nodeId) {
      this.nodes = this.nodes.filter((n) => n.id !== nodeId);
      this.nodeById.delete(nodeId);
      const remainingEdges = this.edges.filter((e) => e.src !== nodeId && e.dst !== nodeId);
      this._rebuildEdges(remainingEdges);
      if (this.selected && this.selected.kind === "node" && this.selected.data.id === nodeId) {
        this.selected = null;
      }
      if (this.hovered && this.hovered.kind === "node" && this.hovered.data.id === nodeId) {
        this.hovered = null;
      }
      this.render();
    }

    removeEdgeById(edgeId) {
      const remainingEdges = this.edges.filter((e) => e.id !== edgeId);
      this._rebuildEdges(remainingEdges);
      if (this.selected && this.selected.kind === "edge" && this.selected.data.id === edgeId) {
        this.selected = null;
      }
      if (this.hovered && this.hovered.kind === "edge" && this.hovered.data.id === edgeId) {
        this.hovered = null;
      }
      this.render();
    }

    exportPngDataUrl() {
      const off = document.createElement("canvas");
      off.width = this.canvas.width;
      off.height = this.canvas.height;
      const octx = off.getContext("2d");
      if (!octx) return this.canvas.toDataURL("image/png");
      const bg = window.getComputedStyle(document.documentElement).getPropertyValue("--bg-canvas").trim() || "#090c12";
      octx.fillStyle = bg;
      octx.fillRect(0, 0, off.width, off.height);
      octx.drawImage(this.canvas, 0, 0);
      return off.toDataURL("image/png");
    }

    reheat(amount = 1.0) {
      this.energy = Math.max(this.energy, amount);
      this._ensureLoop();
    }

    setPhysicsRunning(running) {
      this.physicsRunning = running;
      if (running) {
        this.reheat(0.8);
      }
      this.render();
    }

    zoomBy(factor, pivotScreenX = this.width / 2, pivotScreenY = this.height / 2) {
      const before = this.screenToWorld(pivotScreenX, pivotScreenY);
      this.scale = Math.max(0.18, Math.min(4.0, this.scale * factor));
      const after = this.screenToWorld(pivotScreenX, pivotScreenY);
      this.camX += (after.x - before.x);
      this.camY += (after.y - before.y);
      this.render();
    }

    fitView() {
      if (this.nodes.length === 0) {
        this.camX = 0;
        this.camY = 0;
        this.scale = 1;
        this.render();
        return;
      }
      let minX = Infinity;
      let maxX = -Infinity;
      let minY = Infinity;
      let maxY = -Infinity;
      for (const n of this.nodes) {
        if (n.x < minX) minX = n.x;
        if (n.x > maxX) maxX = n.x;
        if (n.y < minY) minY = n.y;
        if (n.y > maxY) maxY = n.y;
      }
      const pad = 80;
      const spanX = Math.max(120, (maxX - minX) + pad * 2);
      const spanY = Math.max(120, (maxY - minY) + pad * 2);
      const fitScale = Math.min(this.width / spanX, this.height / spanY);
      this.scale = Math.max(0.25, Math.min(1.35, fitScale));
      this.camX = -(minX + maxX) / 2;
      this.camY = -(minY + maxY) / 2;
      this.render();
    }

    selectNodeById(nodeId) {
      const found = this.nodeById.get(nodeId);
      if (!found) return;
      this.selected = { kind: "node", data: found };
      this.camX = -found.x;
      this.camY = -found.y;
      if (this.scale < 0.9) this.scale = 1.05;
      if (this.onSelect) this.onSelect(this.selected);
      this.render();
    }

    screenToWorld(sx, sy) {
      return {
        x: (sx - this.width / 2) / this.scale - this.camX,
        y: (sy - this.height / 2) / this.scale - this.camY,
      };
    }

    _ensureLoop() {
      if (this.rafId !== null) return;
      const tick = () => {
        this.rafId = null;
        if (this.physicsRunning && this.nodes.length > 0 && (this.energy > 0.015 || this.dragMode === "node")) {
          const motion = this._stepPhysics();
          this.energy = Math.max(this.energy * 0.985, Math.min(1.0, motion * 0.25));
          this.render();
          if (this.energy > 0.015 || this.dragMode === "node") {
            this.rafId = window.requestAnimationFrame(tick);
          }
        } else {
          this.render();
        }
      };
      this.rafId = window.requestAnimationFrame(tick);
    }

    _stepPhysics() {
      const nodes = this.nodes;
      const edges = this.edges;
      const nCount = nodes.length;
      if (nCount === 0) return 0;

      const repulsion = 18500;
      const springLength = 165;
      const springK = 0.040;
      const centerK = 0.010;
      const damping = 0.83;
      const maxVel = 22;

      // Pairwise Coulomb repulsion
      for (let i = 0; i < nCount; i += 1) {
        const a = nodes[i];
        for (let j = i + 1; j < nCount; j += 1) {
          const b = nodes[j];
          let dx = b.x - a.x;
          let dy = b.y - a.y;
          let distSq = dx * dx + dy * dy;
          if (distSq < 1) {
            dx = (i % 2 === 0 ? 1 : -1) * 1.5;
            dy = (j % 2 === 0 ? 1 : -1) * 1.5;
            distSq = dx * dx + dy * dy;
          }
          const dist = Math.sqrt(distSq);
          const force = repulsion / (distSq + 220);
          const fx = (dx / dist) * force;
          const fy = (dy / dist) * force;
          a.vx -= fx;
          a.vy -= fy;
          b.vx += fx;
          b.vy += fy;
        }
      }

      // Hooke spring attraction along edges
      for (let i = 0; i < edges.length; i += 1) {
        const e = edges[i];
        if (e.src === e.dst) continue;
        const src = this.nodeById.get(e.src);
        const dst = this.nodeById.get(e.dst);
        if (!src || !dst) continue;
        const dx = dst.x - src.x;
        const dy = dst.y - src.y;
        const dist = Math.sqrt(dx * dx + dy * dy) || 1;
        const disp = dist - springLength;
        const force = disp * springK;
        const fx = (dx / dist) * force;
        const fy = (dy / dist) * force;
        src.vx += fx;
        src.vy += fy;
        dst.vx -= fx;
        dst.vy -= fy;
      }

      // Centering gravity + integration
      let totalSpeed = 0;
      for (let i = 0; i < nCount; i += 1) {
        const n = nodes[i];
        if (this.dragMode === "node" && this.dragNode === n) {
          n.vx = 0;
          n.vy = 0;
          continue;
        }
        n.vx = (n.vx - n.x * centerK) * damping;
        n.vy = (n.vy - n.y * centerK) * damping;

        const speed = Math.sqrt(n.vx * n.vx + n.vy * n.vy);
        if (speed > maxVel) {
          n.vx = (n.vx / speed) * maxVel;
          n.vy = (n.vy / speed) * maxVel;
        }
        n.x += n.vx;
        n.y += n.vy;
        totalSpeed += speed;
      }

      return totalSpeed / nCount;
    }

    _edgeGeometry(edge) {
      const src = this.nodeById.get(edge.src);
      const dst = this.nodeById.get(edge.dst);
      if (!src || !dst) return null;

      if (edge.src === edge.dst) {
        const srcR = this._nodeRadius(src);
        const loopR = edge.curveOffset || 42;
        return {
          isLoop: true,
          src,
          dst,
          cx: src.x,
          cy: src.y - srcR - loopR * 0.72,
          loopR,
          labelX: src.x,
          labelY: src.y - srcR - loopR * 1.48,
        };
      }

      const dx = dst.x - src.x;
      const dy = dst.y - src.y;
      const dist = Math.sqrt(dx * dx + dy * dy) || 1;
      const nx = -dy / dist;
      const ny = dx / dist;

      const midX = (src.x + dst.x) / 2;
      const midY = (src.y + dst.y) / 2;
      const ctrlX = midX + nx * edge.curveOffset;
      const ctrlY = midY + ny * edge.curveOffset;

      // Quadratic midpoint at t = 0.5
      const labelX = 0.25 * src.x + 0.5 * ctrlX + 0.25 * dst.x;
      const labelY = 0.25 * src.y + 0.5 * ctrlY + 0.25 * dst.y;

      return {
        isLoop: false,
        src,
        dst,
        ctrlX,
        ctrlY,
        labelX,
        labelY,
      };
    }

    _hitTest(worldX, worldY) {
      // Nodes take priority (top-most first)
      for (let i = this.nodes.length - 1; i >= 0; i -= 1) {
        const n = this.nodes[i];
        const r = this._nodeRadius(n) + 4;
        const dx = worldX - n.x;
        const dy = worldY - n.y;
        if (dx * dx + dy * dy <= r * r) {
          return { kind: "node", data: n };
        }
      }

      // Edges
      const hitThreshold = 9 / Math.max(this.scale, 0.5);
      for (let i = this.edges.length - 1; i >= 0; i -= 1) {
        const e = this.edges[i];
        const geom = this._edgeGeometry(e);
        if (!geom) continue;
        if (geom.isLoop) {
          const d = Math.hypot(worldX - geom.cx, worldY - geom.cy);
          if (Math.abs(d - geom.loopR * 0.72) <= hitThreshold + 4) {
            return { kind: "edge", data: e };
          }
        } else {
          // Sample quadratic bezier for crisp click detection
          for (let s = 1; s <= 11; s += 1) {
            const t = s / 12;
            const omt = 1 - t;
            const px = omt * omt * geom.src.x + 2 * omt * t * geom.ctrlX + t * t * geom.dst.x;
            const py = omt * omt * geom.src.y + 2 * omt * t * geom.ctrlY + t * t * geom.dst.y;
            if (Math.hypot(worldX - px, worldY - py) <= hitThreshold) {
              return { kind: "edge", data: e };
            }
          }
        }
      }
      return null;
    }

    render() {
      const ctx = this.ctx;
      const isDark = document.documentElement.getAttribute("data-theme") !== "light";

      ctx.save();
      ctx.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
      ctx.clearRect(0, 0, this.width, this.height);

      if (this.nodes.length === 0) {
        ctx.restore();
        return;
      }

      ctx.translate(this.width / 2, this.height / 2);
      ctx.scale(this.scale, this.scale);
      ctx.translate(this.camX, this.camY);

      const edgeStroke = isDark ? "rgba(148, 163, 184, 0.42)" : "rgba(71, 85, 105, 0.40)";
      const edgeHighlight = "#818cf8";
      const pathGlow = isDark ? "rgba(34, 211, 238, 0.36)" : "rgba(6, 182, 212, 0.34)";
      const pathStroke = isDark ? "#facc15" : "#d97706";
      const labelBg = isDark ? "rgba(13, 17, 26, 0.78)" : "rgba(255, 255, 255, 0.86)";
      const labelBorder = isDark ? "rgba(148, 163, 184, 0.22)" : "rgba(15, 23, 42, 0.14)";
      const labelText = isDark ? "#cbd5e1" : "#334155";
      const nodeLabelColor = isDark ? "#e2e8f0" : "#0f172a";

      const isPathOverlay = Boolean(this.overlay && this.overlay.kind === "path");
      const pathNodeIds = isPathOverlay ? this.overlay.pathNodeIds : null;
      const pathEdgeIds = isPathOverlay ? this.overlay.pathEdgeIds : null;

      // 1. Draw Edges (regular -> highlighted path -> selected/hovered on top)
      const regularEdges = [];
      const highlightedPathEdges = [];
      const activeEdges = [];
      for (let i = 0; i < this.edges.length; i += 1) {
        const edge = this.edges[i];
        const isSelected = this.selected && this.selected.kind === "edge" && this.selected.data.id === edge.id;
        const isHovered = this.hovered && this.hovered.kind === "edge" && this.hovered.data.id === edge.id;
        const isPathEdge = Boolean(pathEdgeIds && pathEdgeIds.has(edge.id));
        if (isSelected || isHovered) activeEdges.push({ edge, isPathEdge });
        else if (isPathEdge) highlightedPathEdges.push(edge);
        else regularEdges.push(edge);
      }

      const drawEdge = (edge, active, isPathEdge) => {
        const geom = this._edgeGeometry(edge);
        if (!geom) return;

        ctx.save();
        if (isPathOverlay && !isPathEdge && !active) {
          ctx.globalAlpha = 0.26;
        }

        const dstR = this._nodeRadius(geom.dst);
        const primaryStroke = active ? edgeHighlight : (isPathEdge ? pathStroke : edgeStroke);

        if (geom.isLoop) {
          const r = geom.loopR * 0.72;
          if (isPathEdge) {
            ctx.strokeStyle = pathGlow;
            ctx.lineWidth = 8;
            ctx.beginPath();
            ctx.arc(geom.cx, geom.cy, r, 0.35 * Math.PI, 2.15 * Math.PI);
            ctx.stroke();
          }
          ctx.strokeStyle = primaryStroke;
          ctx.fillStyle = primaryStroke;
          ctx.lineWidth = active ? 2.6 : (isPathEdge ? 3.8 : 1.5);
          ctx.beginPath();
          ctx.arc(geom.cx, geom.cy, r, 0.35 * Math.PI, 2.15 * Math.PI);
          ctx.stroke();

          // Arrowhead on self-loop
          const endAngle = 2.15 * Math.PI;
          const ax = geom.cx + Math.cos(endAngle) * r;
          const ay = geom.cy + Math.sin(endAngle) * r;
          this._drawArrowhead(ctx, ax, ay, endAngle + Math.PI / 2, isPathEdge ? 9.5 : 7.5);
        } else {
          // Stop line cleanly at destination node circle border
          const endDx = geom.dst.x - geom.ctrlX;
          const endDy = geom.dst.y - geom.ctrlY;
          const endLen = Math.hypot(endDx, endDy) || 1;
          const targetX = geom.dst.x - (endDx / endLen) * (dstR + 4);
          const targetY = geom.dst.y - (endDy / endLen) * (dstR + 4);

          if (isPathEdge) {
            ctx.strokeStyle = pathGlow;
            ctx.lineWidth = 8.5;
            ctx.lineCap = "round";
            ctx.beginPath();
            ctx.moveTo(geom.src.x, geom.src.y);
            ctx.quadraticCurveTo(geom.ctrlX, geom.ctrlY, targetX, targetY);
            ctx.stroke();
          }

          ctx.strokeStyle = primaryStroke;
          ctx.fillStyle = primaryStroke;
          ctx.lineWidth = active ? 2.6 : (isPathEdge ? 3.8 : 1.5);
          ctx.beginPath();
          ctx.moveTo(geom.src.x, geom.src.y);
          ctx.quadraticCurveTo(geom.ctrlX, geom.ctrlY, targetX, targetY);
          ctx.stroke();

          const angle = Math.atan2(endDy, endDx);
          this._drawArrowhead(ctx, targetX, targetY, angle, isPathEdge ? 10 : 8);
        }

        // Relationship type pill at edge midpoint:
        // Hide tiny edge labels when zoomed out (scale < 0.52), while always showing hovered/selected/path edges.
        if (active || isPathEdge || this.scale >= 0.52) {
          const pillAlpha = (active || isPathEdge) ? 1 : Math.min(1, 0.35 + ((this.scale - 0.52) / 0.18) * 0.65);
          ctx.globalAlpha = (isPathOverlay && !isPathEdge && !active) ? pillAlpha * 0.32 : pillAlpha;
          ctx.font = "600 9.5px ui-monospace, SFMono-Regular, Menlo, monospace";
          const text = edge.rel_type;
          const tw = ctx.measureText(text).width;
          const pw = tw + 12;
          const ph = 16;
          const rx = geom.labelX - pw / 2;
          const ry = geom.labelY - ph / 2;

          ctx.fillStyle = active ? "#6366f1" : (isPathEdge ? (isDark ? "#083344" : "#fef3c7") : labelBg);
          ctx.strokeStyle = active ? "#818cf8" : (isPathEdge ? pathStroke : labelBorder);
          ctx.lineWidth = isPathEdge ? 1.4 : 1;
          this._roundRect(ctx, rx, ry, pw, ph, 7);
          ctx.fill();
          ctx.stroke();

          ctx.fillStyle = active ? "#ffffff" : (isPathEdge ? (isDark ? "#fde047" : "#92400e") : labelText);
          ctx.textAlign = "center";
          ctx.textBaseline = "middle";
          ctx.fillText(text, geom.labelX, geom.labelY + 0.5);
        }
        ctx.restore();
      };

      for (let i = 0; i < regularEdges.length; i += 1) {
        drawEdge(regularEdges[i], false, false);
      }
      for (let i = 0; i < highlightedPathEdges.length; i += 1) {
        drawEdge(highlightedPathEdges[i], false, true);
      }
      for (let i = 0; i < activeEdges.length; i += 1) {
        drawEdge(activeEdges[i].edge, true, activeEdges[i].isPathEdge);
      }

      // 2. Draw Nodes
      for (let i = 0; i < this.nodes.length; i += 1) {
        const node = this.nodes[i];
        const isSelected = this.selected && this.selected.kind === "node" && this.selected.data.id === node.id;
        const isHovered = this.hovered && this.hovered.kind === "node" && this.hovered.data.id === node.id;
        const isPathNode = Boolean(pathNodeIds && pathNodeIds.has(node.id));
        const r = this._nodeRadius(node);
        const fill = this._nodeFillColor(node);

        ctx.save();
        if (isPathOverlay && !isPathNode && !isSelected && !isHovered) {
          ctx.globalAlpha = 0.42;
        }

        // Glowing cyan/gold halo for highlighted path nodes
        if (isPathNode) {
          ctx.beginPath();
          ctx.arc(node.x, node.y, r + 9, 0, Math.PI * 2);
          ctx.fillStyle = pathGlow;
          ctx.fill();

          ctx.beginPath();
          ctx.arc(node.x, node.y, r + 4.5, 0, Math.PI * 2);
          ctx.lineWidth = 2.4;
          ctx.strokeStyle = pathStroke;
          ctx.stroke();
        }

        // Subtle cyan aura on prominent PageRank nodes
        if (this.overlay && this.overlay.kind === "pagerank" && r >= 27) {
          ctx.beginPath();
          ctx.arc(node.x, node.y, r + 5, 0, Math.PI * 2);
          ctx.fillStyle = "rgba(6, 182, 212, 0.22)";
          ctx.fill();
        }

        // Selection / hover halo
        if (isSelected || isHovered) {
          ctx.beginPath();
          ctx.arc(node.x, node.y, r + 7, 0, Math.PI * 2);
          ctx.fillStyle = isSelected ? "rgba(99, 102, 241, 0.28)" : "rgba(148, 163, 184, 0.18)";
          ctx.fill();
        }

        // Main node circle
        ctx.beginPath();
        ctx.arc(node.x, node.y, r, 0, Math.PI * 2);
        ctx.fillStyle = fill;
        ctx.fill();

        // Crisp border ring
        ctx.lineWidth = isSelected ? 3 : (isPathNode ? 2.5 : 2);
        ctx.strokeStyle = isSelected
          ? "#ffffff"
          : (isPathNode ? "#22d3ee" : (isDark ? "rgba(255,255,255,0.28)" : "rgba(15,23,42,0.18)"));
        ctx.stroke();

        // Inner badge text (primary label initial / short tag)
        const primaryLabel = (node.labels && node.labels[0]) ? node.labels[0] : "N";
        const monogram = primaryLabel.slice(0, 1).toUpperCase();
        const fontPx = Math.round(Math.max(10, Math.min(16, r * 0.55)));
        ctx.fillStyle = "#ffffff";
        ctx.font = `700 ${fontPx}px -apple-system, BlinkMacSystemFont, sans-serif`;
        ctx.textAlign = "center";
        ctx.textBaseline = "middle";
        ctx.fillText(monogram, node.x, node.y + 0.5);

        // Node caption + optional analytics mini badge below circle
        if (this.scale >= 0.35) {
          const title = node.displayTitle.length > 22
            ? `${node.displayTitle.slice(0, 20)}…`
            : node.displayTitle;
          ctx.font = "600 11px -apple-system, BlinkMacSystemFont, sans-serif";
          const tw = ctx.measureText(title).width;
          const py = node.y + r + 13;

          ctx.fillStyle = isDark ? "rgba(9, 12, 18, 0.74)" : "rgba(248, 250, 252, 0.86)";
          this._roundRect(ctx, node.x - tw / 2 - 5, py - 8, tw + 10, 16, 4);
          ctx.fill();

          ctx.fillStyle = nodeLabelColor;
          ctx.textAlign = "center";
          ctx.textBaseline = "middle";
          ctx.fillText(title, node.x, py);

          const badgeText = this.overlay && this.overlay.badges && this.overlay.badges.get(node.id);
          if (badgeText) {
            ctx.font = "700 9.5px ui-monospace, SFMono-Regular, Menlo, monospace";
            const bw = ctx.measureText(badgeText).width + 10;
            const bh = 14;
            const by = py + 15;
            const isTri = this.overlay.kind === "triangles";
            ctx.fillStyle = isTri
              ? (isDark ? "rgba(249, 115, 22, 0.24)" : "rgba(249, 115, 22, 0.16)")
              : (isDark ? "rgba(6, 182, 212, 0.24)" : "rgba(6, 182, 212, 0.16)");
            ctx.strokeStyle = isTri
              ? (isDark ? "rgba(251, 146, 60, 0.75)" : "rgba(234, 88, 12, 0.55)")
              : (isDark ? "rgba(34, 211, 238, 0.75)" : "rgba(8, 145, 178, 0.55)");
            ctx.lineWidth = 1;
            this._roundRect(ctx, node.x - bw / 2, by - bh / 2, bw, bh, 7);
            ctx.fill();
            ctx.stroke();

            ctx.fillStyle = isTri
              ? (isDark ? "#fdba74" : "#c2410c")
              : (isDark ? "#67e8f9" : "#0e7490");
            ctx.fillText(badgeText, node.x, by + 0.5);
          }
        }

        ctx.restore();
      }

      ctx.restore();
    }

    _drawArrowhead(ctx, x, y, angle, size) {
      ctx.beginPath();
      ctx.moveTo(x, y);
      ctx.lineTo(x - size * Math.cos(angle - 0.42), y - size * Math.sin(angle - 0.42));
      ctx.lineTo(x - size * Math.cos(angle + 0.42), y - size * Math.sin(angle + 0.42));
      ctx.closePath();
      ctx.fill();
    }

    _roundRect(ctx, x, y, w, h, r) {
      ctx.beginPath();
      ctx.moveTo(x + r, y);
      ctx.lineTo(x + w - r, y);
      ctx.quadraticCurveTo(x + w, y, x + w, y + r);
      ctx.lineTo(x + w, y + h - r);
      ctx.quadraticCurveTo(x + w, y + h, x + w - r, y + h);
      ctx.lineTo(x + r, y + h);
      ctx.quadraticCurveTo(x, y + h, x, y + h - r);
      ctx.lineTo(x, y + r);
      ctx.quadraticCurveTo(x, y, x + r, y);
      ctx.closePath();
    }

    _canvasCoords(evt) {
      const rect = this.canvas.getBoundingClientRect();
      return {
        sx: evt.clientX - rect.left,
        sy: evt.clientY - rect.top,
      };
    }

    _bindEvents() {
      this.canvas.addEventListener("pointerdown", (evt) => {
        if (evt.button !== 0) return;
        this.canvas.setPointerCapture(evt.pointerId);
        const { sx, sy } = this._canvasCoords(evt);
        const world = this.screenToWorld(sx, sy);
        const hit = this._hitTest(world.x, world.y);

        this.dragMoved = false;
        this.lastClientX = evt.clientX;
        this.lastClientY = evt.clientY;

        if (hit && hit.kind === "node") {
          this.dragMode = "node";
          this.dragNode = hit.data;
          this.canvas.classList.add("dragging");
          this.reheat(0.45);
        } else {
          this.dragMode = "pan";
          this.dragNode = null;
          this.canvas.classList.add("dragging");
        }
      });

      this.canvas.addEventListener("pointermove", (evt) => {
        const { sx, sy } = this._canvasCoords(evt);
        const world = this.screenToWorld(sx, sy);

        if (this.dragMode === "node" && this.dragNode) {
          const dx = evt.clientX - this.lastClientX;
          const dy = evt.clientY - this.lastClientY;
          if (Math.hypot(dx, dy) > 2) this.dragMoved = true;
          this.dragNode.x = world.x;
          this.dragNode.y = world.y;
          this.dragNode.vx = 0;
          this.dragNode.vy = 0;
          this.reheat(0.35);
          this.render();
          return;
        }

        if (this.dragMode === "pan") {
          const dx = evt.clientX - this.lastClientX;
          const dy = evt.clientY - this.lastClientY;
          if (Math.hypot(dx, dy) > 2) this.dragMoved = true;
          this.camX += dx / this.scale;
          this.camY += dy / this.scale;
          this.lastClientX = evt.clientX;
          this.lastClientY = evt.clientY;
          this.render();
          return;
        }

        const hit = this._hitTest(world.x, world.y);
        const prevKey = this.hovered ? `${this.hovered.kind}:${this.hovered.data.id}` : null;
        const nextKey = hit ? `${hit.kind}:${hit.data.id}` : null;
        if (prevKey !== nextKey) {
          this.hovered = hit;
          this.canvas.classList.toggle("hovering", Boolean(hit));
          this.render();
        }
      });

      this.canvas.addEventListener("pointerup", (evt) => {
        const wasDragging = this.dragMode !== null;
        const moved = this.dragMoved;
        this.dragMode = null;
        this.dragNode = null;
        this.canvas.classList.remove("dragging");

        if (wasDragging && !moved) {
          const { sx, sy } = this._canvasCoords(evt);
          const world = this.screenToWorld(sx, sy);
          const hit = this._hitTest(world.x, world.y);
          this.selected = hit;
          if (this.onSelect) this.onSelect(hit);
          this.render();
        }
      });

      this.canvas.addEventListener("dblclick", (evt) => {
        const { sx, sy } = this._canvasCoords(evt);
        const world = this.screenToWorld(sx, sy);
        const hit = this._hitTest(world.x, world.y);
        if (hit && hit.kind === "node" && this.onNodeDblClick) {
          this.onNodeDblClick(hit.data);
        }
      });

      this.canvas.addEventListener("wheel", (evt) => {
        evt.preventDefault();
        const { sx, sy } = this._canvasCoords(evt);
        const factor = evt.deltaY < 0 ? 1.12 : 0.89;
        this.zoomBy(factor, sx, sy);
      }, { passive: false });
    }
  }

  // =========================================================================
  // Application State & Controller
  // =========================================================================
  const state = {
    overview: null,
    schema: { indexes: [], range_indexes: [], constraints: [] },
    lastQueryResp: null,
    lastRawJson: {},
    lastPlan: "",
    lastPlanIsProfile: false,
    activeTab: "graph",
    tableSort: { col: -1, asc: true },
    benchmarks: null,
    benchMetric: "throughput", // "throughput" | "latency"
    clearArmedTimer: null,
    inspectDeleteTimer: null,
    queryInFlight: false,
    uiBound: false,
    lastPresetTrigger: { idx: -1, ts: 0 },
    paramsOpen: false,
    refCategory: "all",
    refQuery: "",
    history: [],
  };

  // DOM Elements
  const el = {
    versionPill: document.getElementById("version-pill"),
    statNodes: document.getElementById("stat-nodes"),
    statEdges: document.getElementById("stat-edges"),
    storageBadge: document.getElementById("storage-badge"),
    storageBadgeText: document.getElementById("storage-badge-text"),
    btnFlush: document.getElementById("btn-flush"),
    btnCompact: document.getElementById("btn-compact"),
    btnSeed: document.getElementById("btn-seed"),
    btnEmptySeed: document.getElementById("btn-empty-seed"),
    btnClear: document.getElementById("btn-clear"),
    btnClearLabel: document.getElementById("btn-clear-label"),
    btnRef: document.getElementById("btn-ref"),
    btnTheme: document.getElementById("btn-theme"),
    iconSun: document.getElementById("icon-sun"),
    iconMoon: document.getElementById("icon-moon"),

    labelsCount: document.getElementById("labels-count"),
    sidebarLabels: document.getElementById("sidebar-labels"),
    reltypesCount: document.getElementById("reltypes-count"),
    sidebarReltypes: document.getElementById("sidebar-reltypes"),
    indexesCount: document.getElementById("indexes-count"),
    sidebarIndexes: document.getElementById("sidebar-indexes"),
    formCreateIndex: document.getElementById("form-create-index"),
    idxKind: document.getElementById("idx-kind"),
    idxLabel: document.getElementById("idx-label"),
    idxProp: document.getElementById("idx-prop"),
    sidebarPresets: document.getElementById("sidebar-presets"),

    historySelect: document.getElementById("history-select"),
    btnToggleParams: document.getElementById("btn-toggle-params"),
    paramsStatusDot: document.getElementById("params-status-dot"),
    paramsDrawer: document.getElementById("params-drawer"),
    paramsValidation: document.getElementById("params-validation"),
    btnParamsClear: document.getElementById("btn-params-clear"),
    paramsInput: document.getElementById("params-input"),
    telemetryBadge: document.getElementById("telemetry-badge"),
    cypherInput: document.getElementById("cypher-input"),
    btnRun: document.getElementById("btn-run"),
    btnExplain: document.getElementById("btn-explain"),
    btnProfile: document.getElementById("btn-profile"),
    queryError: document.getElementById("query-error"),
    queryErrorText: document.getElementById("query-error-text"),

    badgeGraph: document.getElementById("badge-graph"),
    badgeTable: document.getElementById("badge-table"),
    graphCanvas: document.getElementById("graph-canvas"),
    analyticsOverlayBanner: document.getElementById("analytics-overlay-banner"),
    analyticsOverlayText: document.getElementById("analytics-overlay-text"),
    btnClearOverlay: document.getElementById("btn-clear-overlay"),
    graphLegend: document.getElementById("graph-legend"),
    graphEmpty: document.getElementById("graph-empty"),
    btnZoomIn: document.getElementById("btn-zoom-in"),
    btnZoomOut: document.getElementById("btn-zoom-out"),
    btnFit: document.getElementById("btn-fit"),
    btnPhysics: document.getElementById("btn-physics"),
    btnRelayout: document.getElementById("btn-relayout"),
    btnOpenCreateNode: document.getElementById("btn-open-create-node"),
    btnOpenCreateEdge: document.getElementById("btn-open-create-edge"),
    btnExportPng: document.getElementById("btn-export-png"),

    inspectorDrawer: document.getElementById("inspector-drawer"),
    inspectorKind: document.getElementById("inspector-kind"),
    inspectorId: document.getElementById("inspector-id"),
    inspectorBody: document.getElementById("inspector-body"),
    btnInspectorClose: document.getElementById("btn-inspector-close"),

    tableToolbar: document.getElementById("table-toolbar"),
    tableSummary: document.getElementById("table-summary"),
    btnExportCsv: document.getElementById("btn-export-csv"),
    tableContainer: document.getElementById("table-container"),

    explainCallout: document.getElementById("explain-callout"),
    explainTree: document.getElementById("explain-tree"),

    jsonMeta: document.getElementById("json-meta"),
    jsonPre: document.getElementById("json-pre"),
    btnCopyJson: document.getElementById("btn-copy-json"),

    benchContainer: document.getElementById("bench-container"),

    modalCreate: document.getElementById("modal-create"),
    modalCreateTitle: document.getElementById("modal-create-title"),
    btnModalCreateClose: document.getElementById("btn-modal-create-close"),
    createTabNode: document.getElementById("create-tab-node"),
    createTabEdge: document.getElementById("create-tab-edge"),
    formCreateNode: document.getElementById("form-create-node"),
    createNodeLabels: document.getElementById("create-node-labels"),
    createNodeProps: document.getElementById("create-node-props"),
    createNodeError: document.getElementById("create-node-error"),
    formCreateEdge: document.getElementById("form-create-edge"),
    createEdgeSrc: document.getElementById("create-edge-src"),
    createEdgeDst: document.getElementById("create-edge-dst"),
    createEdgeSrcPreview: document.getElementById("create-edge-src-preview"),
    createEdgeDstPreview: document.getElementById("create-edge-dst-preview"),
    nodeIdDatalist: document.getElementById("node-id-datalist"),
    createEdgeType: document.getElementById("create-edge-type"),
    createEdgeProps: document.getElementById("create-edge-props"),
    createEdgeError: document.getElementById("create-edge-error"),

    modalRef: document.getElementById("modal-ref"),
    btnModalRefClose: document.getElementById("btn-modal-ref-close"),
    refSearch: document.getElementById("ref-search"),
    refFilterBar: document.getElementById("ref-filter-bar"),
    refSummary: document.getElementById("ref-summary"),
    refList: document.getElementById("ref-list"),

    toastContainer: document.getElementById("toast-container"),
  };

  const viewport = new GraphViewport(el.graphCanvas, renderInspector, expandNodeNeighbors);

  // --- Toast helper ---
  function toast(message, kind = "ok") {
    const div = document.createElement("div");
    div.className = `toast ${kind}`;
    div.textContent = message;
    el.toastContainer.appendChild(div);
    window.setTimeout(() => {
      div.remove();
    }, 3200);
  }

  // --- HTTP helper ---
  async function apiRequest(method, url, payload) {
    const opts = { method, headers: {} };
    if (payload !== undefined) {
      opts.headers["Content-Type"] = "application/json";
      opts.body = JSON.stringify(payload);
    }
    const resp = await fetch(url, opts);
    const data = await resp.json();
    return { status: resp.status, ok: resp.ok, data };
  }

  // --- Theme management ---
  function applyTheme(theme) {
    document.documentElement.setAttribute("data-theme", theme);
    el.iconSun.hidden = theme === "light";
    el.iconMoon.hidden = theme !== "light";
    try {
      window.localStorage.setItem("rgdb_studio_theme", theme);
    } catch (_) {
      // Ignore storage quota / privacy mode errors
    }
    viewport.render();
  }

  function initTheme() {
    let saved = "dark";
    try {
      saved = window.localStorage.getItem("rgdb_studio_theme") || "dark";
    } catch (_) {
      saved = "dark";
    }
    applyTheme(saved === "light" ? "light" : "dark");
  }

  // --- Query History ---
  function loadHistory() {
    try {
      const raw = window.localStorage.getItem("rgdb_studio_history");
      if (raw) {
        const parsed = JSON.parse(raw);
        if (Array.isArray(parsed)) state.history = parsed.slice(0, 20);
      }
    } catch (_) {
      state.history = [];
    }
    renderHistoryDropdown();
  }

  function pushHistory(cypher) {
    const trimmed = cypher.trim();
    if (!trimmed) return;
    state.history = [trimmed, ...state.history.filter((item) => item !== trimmed)].slice(0, 20);
    try {
      window.localStorage.setItem("rgdb_studio_history", JSON.stringify(state.history));
    } catch (_) {
      // ignore
    }
    renderHistoryDropdown();
  }

  function renderHistoryDropdown() {
    el.historySelect.innerHTML = `<option value="">Query History (${state.history.length})…</option>`;
    state.history.forEach((item, idx) => {
      const opt = document.createElement("option");
      opt.value = String(idx);
      const compact = item.replace(/\s+/g, " ");
      opt.textContent = compact.length > 52 ? `${compact.slice(0, 50)}…` : compact;
      el.historySelect.appendChild(opt);
    });
  }

  // --- Auto-resize Cypher textarea ---
  function autoResizeEditor() {
    el.cypherInput.style.height = "auto";
    const next = Math.min(210, Math.max(70, el.cypherInput.scrollHeight));
    el.cypherInput.style.height = `${next}px`;
  }

  // --- Tab switching ---
  function switchTab(tabName) {
    state.activeTab = tabName;
    document.querySelectorAll(".tab-btn").forEach((btn) => {
      const active = btn.dataset.tab === tabName;
      btn.classList.toggle("active", active);
      btn.setAttribute("aria-selected", active ? "true" : "false");
    });
    document.querySelectorAll(".tab-panel").forEach((panel) => {
      panel.classList.toggle("active", panel.id === `panel-${tabName}`);
    });
    if (tabName === "graph") {
      window.requestAnimationFrame(() => viewport.resize());
    } else if (tabName === "benchmarks") {
      loadBenchmarks();
    }
  }

  // --- Render Sidebar & Top Bar from Overview ---
  function applyOverview(overview, updateGraphCanvas = false) {
    state.overview = overview;
    el.statNodes.textContent = String(overview.node_count || 0);
    el.statEdges.textContent = String(overview.edge_count || 0);

    const isWal = Boolean(overview.wal_path);
    el.storageBadge.classList.toggle("is-wal", isWal);
    if (isWal) {
      const sizeText = typeof overview.wal_bytes === "number" ? ` · ${formatBytes(overview.wal_bytes)}` : "";
      el.storageBadgeText.textContent = `WAL · ${overview.sync_mode}${sizeText}`;
      el.storageBadge.title = `WAL file: ${overview.wal_path} (${overview.sync_mode}${typeof overview.wal_bytes === "number" ? `, ${overview.wal_bytes.toLocaleString()} bytes` : ""})`;
      el.btnFlush.hidden = false;
      el.btnCompact.hidden = false;
    } else {
      el.storageBadgeText.textContent = "In-Memory";
      el.storageBadge.title = "Ephemeral in-memory graph store (pass --db <PATH> for WAL)";
      el.btnFlush.hidden = true;
      el.btnCompact.hidden = true;
    }

    // Labels
    const labels = overview.labels || [];
    el.labelsCount.textContent = String(labels.length);
    if (labels.length === 0) {
      el.sidebarLabels.innerHTML = `<span class="muted-hint">No labels yet</span>`;
    } else {
      el.sidebarLabels.innerHTML = labels.map((item) => {
        const col = colorForLabel(item.name);
        return `<button class="entity-chip" data-label="${escapeHtml(item.name)}" type="button">
          <span class="chip-dot" style="background:${col}"></span>
          <span>${escapeHtml(item.name)}</span>
          <span class="chip-count">${item.count}</span>
        </button>`;
      }).join("");
    }

    // Rel types
    const rels = overview.rel_types || [];
    el.reltypesCount.textContent = String(rels.length);
    if (rels.length === 0) {
      el.sidebarReltypes.innerHTML = `<span class="muted-hint">No relationships yet</span>`;
    } else {
      el.sidebarReltypes.innerHTML = rels.map((item) => `
        <button class="entity-chip rel-chip" data-rel="${escapeHtml(item.name)}" type="button">
          <span>:${escapeHtml(item.name)}</span>
          <span class="chip-count">${item.count}</span>
        </button>
      `).join("");
    }

    // Schema: Exact Indexes, Range Indexes & Unique Constraints
    state.schema = {
      indexes: overview.indexes || [],
      range_indexes: overview.range_indexes || [],
      constraints: overview.constraints || [],
    };
    renderSchema();

    if (updateGraphCanvas && overview.graph) {
      renderGraphPayload(overview.graph, null);
    }
  }

  function renderSchema() {
    const exact = state.schema.indexes || [];
    const range = state.schema.range_indexes || [];
    const constraints = state.schema.constraints || [];
    const total = exact.length + range.length + constraints.length;
    el.indexesCount.textContent = String(total);
    if (total === 0) {
      el.sidebarIndexes.innerHTML = `<span class="muted-hint">No indexes or constraints</span>`;
      return;
    }

    const items = [
      ...exact.map((idx) => ({ kind: "exact", badge: "EXACT", label: idx.label, property: idx.property })),
      ...range.map((idx) => ({ kind: "range", badge: "RANGE", label: idx.label, property: idx.property })),
      ...constraints.map((c) => ({ kind: "unique", badge: "UNIQUE", label: c.label, property: c.property })),
    ];

    el.sidebarIndexes.innerHTML = items.map((item) => `
      <div class="index-badge kind-${item.kind}">
        <div class="index-badge-main">
          <span class="schema-kind-pill ${item.kind}">${item.badge}</span>
          <span class="index-badge-text" title="(:${escapeHtml(item.label)} {${escapeHtml(item.property)}})">(:${escapeHtml(item.label)} {${escapeHtml(item.property)}})</span>
        </div>
        <button class="index-del-btn" data-schema-kind="${item.kind}" data-drop-label="${escapeHtml(item.label)}" data-drop-prop="${escapeHtml(item.property)}" title="Drop ${item.badge.toLowerCase()}" type="button">&times;</button>
      </div>
    `).join("");
  }

  function renderPresets() {
    const analyticsHtml = [];
    const coreHtml = [];
    CYPHER_PRESETS.forEach((p, i) => {
      const isAnalytics = p.section === "analytics";
      const card = `
        <button class="preset-btn${isAnalytics ? " analytics" : ""}" data-preset="${i}" type="button">
          <div class="preset-top">
            <span class="preset-title">${escapeHtml(p.title)}</span>
            <span class="preset-tag${isAnalytics ? " analytics" : ""}">${escapeHtml(p.tag)}</span>
          </div>
          <span class="preset-desc">${escapeHtml(p.desc)}</span>
        </button>
      `;
      if (isAnalytics) analyticsHtml.push(card);
      else coreHtml.push(card);
    });

    el.sidebarPresets.innerHTML = `
      <div class="preset-group-header analytics">
        <span>Graph Analytics</span>
        <span>${analyticsHtml.length}</span>
      </div>
      ${analyticsHtml.join("")}
      <div class="preset-group-header">
        <span>Core &amp; Advanced Cypher</span>
        <span>${coreHtml.length}</span>
      </div>
      ${coreHtml.join("")}
    `;
  }

  // --- Visual Analytics Overlay Detection from Query Results ---
  function extractAnalyticsOverlay(queryResp) {
    if (!queryResp || !Array.isArray(queryResp.columns) || !Array.isArray(queryResp.rows) || queryResp.rows.length === 0) {
      return null;
    }

    const cols = queryResp.columns;
    const rows = queryResp.rows;
    const lowerCols = cols.map((c) => String(c || "").trim().toLowerCase());

    // Locate first column containing Node cells
    let nodeColIdx = -1;
    for (let c = 0; c < cols.length; c += 1) {
      const hasNode = rows.some((r) => r && r[c] && r[c].kind === "node" && r[c].value && typeof r[c].value.id === "number");
      if (hasNode) {
        nodeColIdx = c;
        break;
      }
    }

    // 1. PageRank Dynamic Node Sizing: node column + numeric score / pr / pagerank column
    if (nodeColIdx >= 0) {
      const scoreColIdx = lowerCols.findIndex((name, idx) =>
        idx !== nodeColIdx && (name === "score" || name === "pr" || name === "pagerank")
      );
      if (scoreColIdx >= 0) {
        const scores = new Map();
        let min = Infinity;
        let max = -Infinity;
        for (let i = 0; i < rows.length; i += 1) {
          const nCell = rows[i][nodeColIdx];
          const sCell = rows[i][scoreColIdx];
          if (
            nCell && nCell.kind === "node" && nCell.value && typeof nCell.value.id === "number" &&
            sCell && sCell.kind === "scalar" && typeof sCell.value === "number" && Number.isFinite(sCell.value)
          ) {
            const nid = nCell.value.id;
            const sc = sCell.value;
            scores.set(nid, sc);
            if (sc < min) min = sc;
            if (sc > max) max = sc;
          }
        }
        if (scores.size > 0) {
          const radii = new Map();
          const badges = new Map();
          const span = max - min;
          scores.forEach((sc, nid) => {
            const t = span > 1e-12 ? (sc - min) / span : 0.5;
            radii.set(nid, 15 + t * 19); // 15px .. 34px
            badges.set(nid, formatCompactNumber(sc));
          });
          return {
            kind: "pagerank",
            radii,
            badges,
            scores,
            min,
            max,
            bannerText: `Analytics Overlay: PageRank Sizing (${scores.size} nodes · ${formatCompactNumber(min)}–${formatCompactNumber(max)})`,
          };
        }
      }

      // 2. Connected Components Community Coloring: node column + componentId column
      const compColIdx = lowerCols.findIndex((name, idx) =>
        idx !== nodeColIdx && (name === "componentid" || name === "component_id" || name === "cluster")
      );
      if (compColIdx >= 0) {
        const clusters = new Map();
        const colors = new Map();
        const clusterCounts = new Map();
        for (let i = 0; i < rows.length; i += 1) {
          const nCell = rows[i][nodeColIdx];
          const cCell = rows[i][compColIdx];
          if (
            nCell && nCell.kind === "node" && nCell.value && typeof nCell.value.id === "number" &&
            cCell && cCell.kind === "scalar" && cCell.value !== null && cCell.value !== undefined
          ) {
            const nid = nCell.value.id;
            const cid = Number(cCell.value);
            if (!clusters.has(nid)) {
              clusters.set(nid, cid);
              colors.set(nid, colorForCluster(cid));
              clusterCounts.set(cid, (clusterCounts.get(cid) || 0) + 1);
            }
          }
        }
        if (clusters.size > 0) {
          const k = clusterCounts.size;
          return {
            kind: "community",
            clusters,
            colors,
            clusterCounts,
            bannerText: `Analytics Overlay: Community Coloring (${k} cluster${k === 1 ? "" : "s"} · ${clusters.size} nodes)`,
          };
        }
      }

      // 3. Triangle Count Heat Overlay: node column + triangles column
      const triColIdx = lowerCols.findIndex((name, idx) =>
        idx !== nodeColIdx && (name === "triangles" || name === "trianglecount")
      );
      if (triColIdx >= 0) {
        const counts = new Map();
        let min = Infinity;
        let max = -Infinity;
        for (let i = 0; i < rows.length; i += 1) {
          const nCell = rows[i][nodeColIdx];
          const tCell = rows[i][triColIdx];
          if (
            nCell && nCell.kind === "node" && nCell.value && typeof nCell.value.id === "number" &&
            tCell && tCell.kind === "scalar" && typeof tCell.value === "number" && Number.isFinite(tCell.value)
          ) {
            const nid = nCell.value.id;
            const cnt = tCell.value;
            counts.set(nid, cnt);
            if (cnt < min) min = cnt;
            if (cnt > max) max = cnt;
          }
        }
        if (counts.size > 0) {
          const radii = new Map();
          const colors = new Map();
          const badges = new Map();
          const span = max - min;
          counts.forEach((cnt, nid) => {
            const t = span > 0 ? (cnt - min) / span : 0.7;
            radii.set(nid, 18 + t * 12); // 18px .. 30px
            colors.set(nid, heatColor(t));
            badges.set(nid, `▲ ${cnt}`);
          });
          return {
            kind: "triangles",
            radii,
            colors,
            badges,
            counts,
            min,
            max,
            bannerText: `Analytics Overlay: Triangle Heat (${counts.size} nodes · max ▲ ${max})`,
          };
        }
      }
    }

    // 4. Shortest / Dijkstra Path Highlighting: any column containing Path cells
    const pathNodeIds = new Set();
    const pathEdgeIds = new Set();
    let pathCount = 0;
    let firstHops = null;
    for (let r = 0; r < rows.length; r += 1) {
      const row = rows[r];
      if (!row) continue;
      for (let c = 0; c < row.length; c += 1) {
        const cell = row[c];
        if (cell && cell.kind === "path" && cell.value) {
          pathCount += 1;
          const p = cell.value;
          if (firstHops === null && typeof p.length === "number") {
            firstHops = p.length;
          }
          if (Array.isArray(p.nodes)) {
            p.nodes.forEach((n) => {
              if (n && typeof n.id === "number") pathNodeIds.add(n.id);
            });
          }
          if (Array.isArray(p.edges)) {
            p.edges.forEach((e) => {
              if (e && typeof e.id === "number") pathEdgeIds.add(e.id);
            });
          }
        }
      }
    }

    if (pathNodeIds.size > 0) {
      const costColIdx = lowerCols.findIndex((name) => name === "totalcost" || name === "cost");
      let totalCost = null;
      if (costColIdx >= 0 && rows[0] && rows[0][costColIdx] && typeof rows[0][costColIdx].value === "number") {
        totalCost = rows[0][costColIdx].value;
      }
      const parts = [];
      if (firstHops !== null) {
        parts.push(`${firstHops} hop${firstHops === 1 ? "" : "s"}`);
      }
      if (pathCount > 1) {
        parts.push(`${pathCount} paths`);
      }
      if (totalCost !== null) {
        parts.push(`totalCost: ${formatCompactNumber(totalCost)}`);
      }
      const detail = parts.length > 0 ? ` (${parts.join(" · ")})` : "";
      return {
        kind: "path",
        pathNodeIds,
        pathEdgeIds,
        totalCost,
        pathCount,
        hops: firstHops,
        bannerText: `Analytics Overlay: Path Highlight${detail}`,
      };
    }

    return null;
  }

  // --- Graph Payload + Legend + Smooth Expand ---
  function syncGraphHud() {
    const nodes = viewport.nodes || [];
    const edges = viewport.edges || [];
    el.badgeGraph.textContent = `${nodes.length}N · ${edges.length}E`;
    el.graphEmpty.hidden = nodes.length > 0;

    const overlay = viewport.overlay;
    if (overlay && overlay.bannerText && nodes.length > 0) {
      el.analyticsOverlayBanner.hidden = false;
      el.analyticsOverlayBanner.className = `analytics-overlay-banner mode-${overlay.kind}`;
      el.analyticsOverlayText.textContent = overlay.bannerText;
    } else {
      el.analyticsOverlayBanner.hidden = true;
      el.analyticsOverlayText.textContent = "";
    }

    // Build legend: Cluster legend in Community overlay, otherwise Label legend
    if (overlay && overlay.kind === "community" && overlay.clusterCounts && overlay.clusterCounts.size > 0) {
      el.graphLegend.innerHTML = Array.from(overlay.clusterCounts.entries())
        .sort((a, b) => a[0] - b[0])
        .map(([cid, cnt]) => `
          <span class="legend-pill">
            <span class="chip-dot" style="background:${colorForCluster(cid)}"></span>
            <span>Cluster ${escapeHtml(cid)}</span>
            <span class="chip-count">${cnt}</span>
          </span>
        `).join("");
      return;
    }

    if (overlay && overlay.kind === "triangles" && overlay.counts && overlay.counts.size > 0) {
      el.graphLegend.innerHTML = `
        <span class="legend-pill"><span class="chip-dot" style="background:#f59e0b"></span><span>Low ▲</span></span>
        <span class="legend-pill"><span class="chip-dot" style="background:#f97316"></span><span>Mid ▲</span></span>
        <span class="legend-pill"><span class="chip-dot" style="background:#f43f5e"></span><span>High ▲ (${escapeHtml(overlay.max)})</span></span>
      `;
      return;
    }

    const counts = new Map();
    for (const n of nodes) {
      const lbl = (n.labels && n.labels[0]) ? n.labels[0] : "Unlabeled";
      counts.set(lbl, (counts.get(lbl) || 0) + 1);
    }
    el.graphLegend.innerHTML = Array.from(counts.entries())
      .sort((a, b) => b[1] - a[1])
      .map(([lbl, cnt]) => `
        <span class="legend-pill">
          <span class="chip-dot" style="background:${colorForLabel(lbl)}"></span>
          <span>${escapeHtml(lbl)}</span>
          <span class="chip-count">${cnt}</span>
        </span>
      `).join("");
  }

  function renderGraphPayload(graphPayload, overlay = null) {
    const nodes = (graphPayload && graphPayload.nodes) ? graphPayload.nodes : [];
    const edges = (graphPayload && graphPayload.edges) ? graphPayload.edges : [];
    viewport.setAnalyticsOverlay(overlay);
    viewport.setGraph({ nodes, edges });
    syncGraphHud();
  }

  function mergeGraphPayload(graphPayload, anchorNodeId = null) {
    const summary = viewport.mergeGraph(graphPayload, anchorNodeId);
    syncGraphHud();
    if (viewport.selected) {
      renderInspector(viewport.selected);
    }
    return summary;
  }

  async function expandNodeNeighbors(node) {
    if (!node || state.queryInFlight) return;
    state.queryInFlight = true;
    setQueryButtonsDisabled(true);
    try {
      const res = await apiRequest("POST", "/api/query", {
        cypher: "MATCH (n)-[r]-(m) WHERE id(n) = $id RETURN n, r, m LIMIT 50",
        params: { id: node.id },
      });
      renderJsonView(res.data, `POST /api/query (expand #${node.id}) · HTTP ${res.status}`);
      if (!res.ok || !res.data.ok) {
        toast(res.data.error || `Failed to expand node #${node.id}`, "err");
        return;
      }
      const delta = mergeGraphPayload(res.data.graph, node.id);
      if (delta.addedNodes > 0 || delta.addedEdges > 0) {
        toast(`Expanded #${node.id}: +${delta.addedNodes} node${delta.addedNodes === 1 ? "" : "s"}, +${delta.addedEdges} edge${delta.addedEdges === 1 ? "" : "s"}`);
      } else {
        toast(`All 1-hop neighbors of #${node.id} are already visible`);
      }
    } catch (err) {
      toast(`Expand failed: ${err.message}`, "err");
    } finally {
      state.queryInFlight = false;
      setQueryButtonsDisabled(false);
    }
  }

  // --- Inline Inspector Drawer (with Live Edit / Add Label / Delete) ---
  function renderInspector(selection) {
    window.clearTimeout(state.inspectDeleteTimer);
    if (!selection) {
      el.inspectorDrawer.hidden = true;
      return;
    }

    el.inspectorDrawer.hidden = false;
    const isNode = selection.kind === "node";
    const data = selection.data;

    el.inspectorKind.textContent = isNode ? "NODE" : "EDGE";
    el.inspectorId.textContent = `#${data.id}`;

    let html = "";
    if (isNode) {
      const labels = data.labels && data.labels.length > 0 ? data.labels : [];
      html += `<div>
        <div class="inspector-section-title">Labels</div>
        <div class="inspector-pills">
          ${labels.length > 0
            ? labels.map((l) => `<span class="label-pill" style="background:${colorForLabel(l)}">:${escapeHtml(l)}</span>`).join("")
            : `<span class="muted-hint">Unlabeled</span>`}
        </div>
        <form class="inspector-inline-form" id="form-inspect-add-label">
          <input type="text" id="inspect-new-label" placeholder="Add label…" autocomplete="off" required />
          <button class="btn btn-secondary btn-xs" type="submit">+ Label</button>
        </form>
      </div>`;
    } else {
      const srcNode = viewport.nodeById.get(data.src);
      const dstNode = viewport.nodeById.get(data.dst);
      html += `<div>
        <div class="inspector-section-title">Relationship</div>
        <div class="inspector-pills">
          <span class="rel-pill">:${escapeHtml(data.rel_type)}</span>
        </div>
      </div>
      <div>
        <div class="inspector-section-title">Endpoints</div>
        <div class="prop-badge">
          #${data.src} (${escapeHtml(srcNode ? nodeDisplayTitle(srcNode) : "Node")}) &rarr; #${data.dst} (${escapeHtml(dstNode ? nodeDisplayTitle(dstNode) : "Node")})
        </div>
      </div>`;
    }

    const entries = Object.entries(data.properties || {});
    html += `<div>
      <div class="inspector-section-title">Properties (${entries.length})</div>`;
    if (entries.length === 0) {
      html += `<span class="muted-hint">No properties</span>`;
    } else {
      html += `<table class="prop-table"><tbody>
        ${entries.map(([k, v]) => `<tr>
          <th>${escapeHtml(k)}</th>
          <td>${formatScalarHtml(v)}</td>
          <td class="prop-ops-cell">
            <button class="prop-icon-btn" data-edit-prop="${escapeHtml(k)}" title="Edit property" type="button">&#9998;</button>
            <button class="prop-icon-btn del" data-del-prop="${escapeHtml(k)}" title="Remove property" type="button">&times;</button>
          </td>
        </tr>`).join("")}
      </tbody></table>`;
    }
    html += `<form class="inspector-inline-form" id="form-inspect-set-prop">
        <input type="text" id="inspect-prop-key" placeholder="key" autocomplete="off" required />
        <input type="text" id="inspect-prop-val" placeholder="value" autocomplete="off" required />
        <button class="btn btn-secondary btn-xs" type="submit">Set</button>
      </form>
    </div>`;

    if (isNode) {
      html += `<div class="inspector-actions">
        <button class="btn btn-primary-soft btn-xs" id="btn-inspect-expand" type="button">Expand 1-Hop</button>
        <button class="btn btn-secondary btn-xs" id="btn-inspect-connect" type="button">+ Edge</button>
        <button class="btn btn-danger-ghost btn-xs" id="btn-inspect-delete" type="button">Delete Node</button>
      </div>`;
    } else {
      html += `<div class="inspector-actions">
        <button class="btn btn-danger-ghost btn-xs" id="btn-inspect-delete" type="button">Delete Edge</button>
      </div>`;
    }

    el.inspectorBody.innerHTML = html;

    const addLabelForm = document.getElementById("form-inspect-add-label");
    if (addLabelForm && isNode) {
      addLabelForm.addEventListener("submit", async (evt) => {
        evt.preventDefault();
        const input = document.getElementById("inspect-new-label");
        const label = input ? input.value.trim() : "";
        if (!label) return;
        await mutateInspectorEntity("add-label", "node", data.id, { label });
      });
    }

    const setPropForm = document.getElementById("form-inspect-set-prop");
    if (setPropForm) {
      setPropForm.addEventListener("submit", async (evt) => {
        evt.preventDefault();
        const keyEl = document.getElementById("inspect-prop-key");
        const valEl = document.getElementById("inspect-prop-val");
        const key = keyEl ? keyEl.value.trim() : "";
        const rawVal = valEl ? valEl.value : "";
        if (!key) return;
        const val = parseSmartPropValue(rawVal);
        await mutateInspectorEntity("set-prop", isNode ? "node" : "edge", data.id, { key, val });
      });
    }

    el.inspectorBody.querySelectorAll("[data-edit-prop]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const key = btn.getAttribute("data-edit-prop");
        const keyEl = document.getElementById("inspect-prop-key");
        const valEl = document.getElementById("inspect-prop-val");
        if (keyEl && valEl && key !== null) {
          keyEl.value = key;
          const currentVal = (data.properties || {})[key];
          valEl.value = typeof currentVal === "string" ? currentVal : JSON.stringify(currentVal);
          valEl.focus();
          valEl.select();
        }
      });
    });

    el.inspectorBody.querySelectorAll("[data-del-prop]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        const key = btn.getAttribute("data-del-prop");
        if (!key) return;
        await mutateInspectorEntity("del-prop", isNode ? "node" : "edge", data.id, { key });
      });
    });

    const expandBtn = document.getElementById("btn-inspect-expand");
    if (expandBtn && isNode) {
      expandBtn.addEventListener("click", () => expandNodeNeighbors(data));
    }

    const connectBtn = document.getElementById("btn-inspect-connect");
    if (connectBtn && isNode) {
      connectBtn.addEventListener("click", () => openCreateModal("edge", data.id));
    }

    const deleteBtn = document.getElementById("btn-inspect-delete");
    if (deleteBtn) {
      deleteBtn.addEventListener("click", async () => {
        if (!deleteBtn.classList.contains("armed")) {
          deleteBtn.classList.add("armed");
          deleteBtn.textContent = isNode ? "Confirm Delete Node?" : "Confirm Delete Edge?";
          window.clearTimeout(state.inspectDeleteTimer);
          state.inspectDeleteTimer = window.setTimeout(() => {
            deleteBtn.classList.remove("armed");
            deleteBtn.textContent = isNode ? "Delete Node" : "Delete Edge";
          }, 3500);
          return;
        }
        window.clearTimeout(state.inspectDeleteTimer);
        await mutateInspectorEntity("delete", isNode ? "node" : "edge", data.id, {});
      });
    }
  }

  async function mutateInspectorEntity(action, kind, id, opts) {
    if (state.queryInFlight) return;
    let cypher = "";
    let params = { id };

    if (kind === "node") {
      if (action === "add-label") {
        cypher = `MATCH (n) WHERE id(n) = $id SET n:${escapeCypherIdent(opts.label)} RETURN n`;
      } else if (action === "set-prop") {
        cypher = `MATCH (n) WHERE id(n) = $id SET n.${escapeCypherIdent(opts.key)} = $val RETURN n`;
        params = { id, val: opts.val };
      } else if (action === "del-prop") {
        cypher = `MATCH (n) WHERE id(n) = $id REMOVE n.${escapeCypherIdent(opts.key)} RETURN n`;
      } else if (action === "delete") {
        cypher = "MATCH (n) WHERE id(n) = $id DETACH DELETE n";
      }
    } else if (action === "set-prop") {
      cypher = `MATCH ()-[r]->() WHERE id(r) = $id SET r.${escapeCypherIdent(opts.key)} = $val RETURN r`;
      params = { id, val: opts.val };
    } else if (action === "del-prop") {
      cypher = `MATCH ()-[r]->() WHERE id(r) = $id REMOVE r.${escapeCypherIdent(opts.key)} RETURN r`;
    } else if (action === "delete") {
      cypher = "MATCH ()-[r]->() WHERE id(r) = $id DELETE r";
    }

    state.queryInFlight = true;
    setQueryButtonsDisabled(true);
    try {
      const res = await apiRequest("POST", "/api/query", { cypher, params });
      renderJsonView(res.data, `POST /api/query (inspector ${action}) · HTTP ${res.status}`);
      if (!res.ok || !res.data.ok) {
        toast(res.data.error || `Inspector ${action} failed`, "err");
        return;
      }

      if (action === "delete") {
        if (kind === "node") viewport.removeNodeById(id);
        else viewport.removeEdgeById(id);
        syncGraphHud();
        renderInspector(null);
        toast(kind === "node" ? `Deleted node #${id}` : `Deleted edge #${id}`);
      } else if (kind === "node") {
        const updatedNode = res.data.graph && (res.data.graph.nodes || []).find((n) => n.id === id);
        if (updatedNode) {
          const live = viewport.updateNodeData(updatedNode);
          syncGraphHud();
          if (live) renderInspector({ kind: "node", data: live });
        }
        toast(action === "add-label" ? `Added label :${opts.label} to #${id}` : `Updated node #${id}`);
      } else {
        const updatedEdge = res.data.graph && (res.data.graph.edges || []).find((e) => e.id === id);
        if (updatedEdge) {
          const live = viewport.updateEdgeData(updatedEdge);
          if (live) renderInspector({ kind: "edge", data: live });
        }
        toast(`Updated edge #${id}`);
      }

      await refreshOverview(false);
    } catch (err) {
      toast(`Inspector update failed: ${err.message}`, "err");
    } finally {
      state.queryInFlight = false;
      setQueryButtonsDisabled(false);
    }
  }

  // --- Table Rendering + Client-Side Column Sorting ---
  function formatScalarHtml(val) {
    if (val === null || val === undefined) {
      return `<span class="val-null">null</span>`;
    }
    if (typeof val === "boolean") {
      return `<span class="val-bool">${val ? "true" : "false"}</span>`;
    }
    if (typeof val === "number") {
      return `<span class="val-num">${Number.isInteger(val) ? val : Number(val.toFixed(4))}</span>`;
    }
    if (Array.isArray(val)) {
      return `<span class="prop-badge">[${val.map((v) => escapeHtml(typeof v === "object" ? JSON.stringify(v) : String(v))).join(", ")}]</span>`;
    }
    if (typeof val === "object") {
      return `<span class="prop-badge">${escapeHtml(JSON.stringify(val))}</span>`;
    }
    return `<span class="val-str">${escapeHtml(val)}</span>`;
  }

  function renderCellHtml(cell) {
    if (!cell) return `<span class="val-null">null</span>`;
    if (cell.kind === "node" && cell.value) {
      const n = cell.value;
      const lbls = (n.labels || []).map((l) => `<span class="label-pill" style="background:${colorForLabel(l)}">:${escapeHtml(l)}</span>`).join("");
      const title = nodeDisplayTitle(n);
      return `<div class="cell-entity">
        ${lbls}
        <button class="prop-badge" data-focus-node="${n.id}" style="cursor:pointer" title="Inspect node in Graph tab">#${n.id} ${escapeHtml(title)}</button>
      </div>`;
    }
    if (cell.kind === "edge" && cell.value) {
      const e = cell.value;
      return `<div class="cell-entity">
        <span class="rel-pill">:${escapeHtml(e.rel_type)}</span>
        <span class="prop-badge">#${e.src} &rarr; #${e.dst}</span>
      </div>`;
    }
    if (cell.kind === "path" && cell.value) {
      const p = cell.value;
      const hops = p.length || 0;
      const chain = (p.nodes || []).map((n) => escapeHtml(nodeDisplayTitle(n))).join(" &rarr; ");
      return `<div class="cell-entity">
        <span class="rel-pill">${hops} hop${hops === 1 ? "" : "s"}</span>
        <span class="prop-badge">${chain || escapeHtml(cell.display)}</span>
      </div>`;
    }
    return formatScalarHtml(cell.value);
  }

  function sortableCellKey(cell) {
    if (!cell) return "";
    if (cell.kind === "scalar") {
      if (cell.value === null || cell.value === undefined) return "";
      if (typeof cell.value === "number") return cell.value;
      return String(cell.value).toLowerCase();
    }
    return String(cell.display || "").toLowerCase();
  }

  function renderTableView(queryResp) {
    if (!queryResp) {
      el.tableToolbar.hidden = true;
      el.tableContainer.innerHTML = `<div class="panel-placeholder">Run a Cypher query to inspect tabular results.</div>`;
      el.badgeTable.textContent = "0";
      return;
    }

    const columns = queryResp.columns || [];
    const rows = queryResp.rows || [];
    el.badgeTable.textContent = String(rows.length);

    if (columns.length === 0) {
      el.tableToolbar.hidden = true;
      el.tableContainer.innerHTML = `<div class="panel-placeholder">${escapeHtml(queryResp.table || "Query executed with 0 projected columns.")}</div>`;
      return;
    }

    const sortedRows = rows.slice();
    if (state.tableSort.col >= 0 && state.tableSort.col < columns.length) {
      const col = state.tableSort.col;
      const dir = state.tableSort.asc ? 1 : -1;
      sortedRows.sort((ra, rb) => {
        const ka = sortableCellKey(ra[col]);
        const kb = sortableCellKey(rb[col]);
        if (typeof ka === "number" && typeof kb === "number") return (ka - kb) * dir;
        return String(ka).localeCompare(String(kb)) * dir;
      });
    }

    el.tableToolbar.hidden = false;
    el.tableSummary.textContent = `${rows.length} row${rows.length === 1 ? "" : "s"} · ${columns.length} column${columns.length === 1 ? "" : "s"} · ${formatDurationUs(queryResp.elapsed_us)}`;

    const headHtml = columns.map((col, idx) => {
      const arrow = state.tableSort.col === idx ? (state.tableSort.asc ? "▲" : "▼") : "";
      return `<th data-sort-col="${idx}">${escapeHtml(col)}<span class="sort-arrow">${arrow}</span></th>`;
    }).join("");

    const bodyHtml = sortedRows.length === 0
      ? `<tr><td colspan="${columns.length}" style="text-align:center;color:var(--text-muted);padding:24px;">(0 rows)</td></tr>`
      : sortedRows.map((row) => `<tr>${columns.map((_, idx) => `<td>${renderCellHtml(row[idx])}</td>`).join("")}</tr>`).join("");

    el.tableContainer.innerHTML = `<table class="result-table"><thead><tr>${headHtml}</tr></thead><tbody>${bodyHtml}</tbody></table>`;

    el.tableContainer.querySelectorAll("th[data-sort-col]").forEach((th) => {
      th.addEventListener("click", () => {
        const colIdx = Number(th.getAttribute("data-sort-col"));
        if (state.tableSort.col === colIdx) {
          state.tableSort.asc = !state.tableSort.asc;
        } else {
          state.tableSort = { col: colIdx, asc: true };
        }
        renderTableView(state.lastQueryResp);
      });
    });

    el.tableContainer.querySelectorAll("[data-focus-node]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const id = Number(btn.getAttribute("data-focus-node"));
        switchTab("graph");
        window.requestAnimationFrame(() => viewport.selectNodeById(id));
      });
    });
  }

  // --- EXPLAIN / PROFILE Plan Highlighting ---
  function classifyPlanOp(opName) {
    if (opName === "PropertyIndexSeek") return "op-index";
    if (opName === "PropertyRangeSeek") return "op-range";
    if (opName === "CallProcedure") return "op-algo";
    if (opName === "LabelScan" || opName === "AllNodesScan" || opName === "SingleRow" || opName === "Argument") return "op-scan";
    if (
      opName.includes("Expand") ||
      opName.includes("ShortestPath") ||
      opName === "OptionalMatch" ||
      opName === "BindPath" ||
      opName === "CartesianProduct"
    ) return "op-expand";
    if (opName.includes("Limit") || opName === "SkipLimit" || opName === "Distinct" || opName === "Sort") return "op-limit";
    if (opName === "Filter") return "op-filter";
    if (
      opName === "Aggregate" ||
      opName === "Unwind" ||
      opName === "With" ||
      opName === "Project" ||
      opName === "Scope" ||
      opName === "Union" ||
      opName === "UnionAll"
    ) return "op-pipe";
    if (opName === "CallSubquery" || opName === "ForeachOp" || opName === "ShowOp" || opName.startsWith("Show")) return "op-subquery";
    if (
      opName === "CreateOp" ||
      opName === "MergeOp" ||
      opName === "SetOp" ||
      opName === "RemoveOp" ||
      opName === "DeleteOp" ||
      opName === "CreateIndexOp" ||
      opName === "DropIndexOp" ||
      opName === "CreateConstraintOp" ||
      opName === "DropConstraintOp"
    ) return "op-write";
    return "op-other";
  }

  function renderExplainView(planText, isProfile = false) {
    state.lastPlan = planText || "";
    state.lastPlanIsProfile = Boolean(isProfile);
    if (!planText) {
      el.explainCallout.hidden = true;
      el.explainTree.innerHTML = `<div class="panel-placeholder">Click <strong>Explain</strong> or <strong>Profile</strong> (or run a query) to inspect its physical execution plan and live operator telemetry.</div>`;
      return;
    }

    const hasProfileMetrics = isProfile || /\[rows=\d+,\s*elapsed_us=\d+\]/.test(planText);
    const usesIndex = planText.includes("PropertyIndexSeek");
    const usesRangeIndex = planText.includes("PropertyRangeSeek");
    const usesLabelScan = planText.includes("LabelScan");
    el.explainCallout.hidden = false;
    if (hasProfileMetrics) {
      el.explainCallout.className = "explain-callout profiled";
      const idxNote = usesRangeIndex
        ? " · Accelerated by <code>PropertyRangeSeek</code>"
        : (usesIndex ? " · Accelerated by <code>PropertyIndexSeek</code>" : "");
      el.explainCallout.innerHTML = `<strong>Live Execution Profile:</strong> Per-operator actual row counts (<code>rows=N</code>) and self timings (<code>elapsed_us=T</code>) collected during execution${idxNote}.`;
    } else if (usesRangeIndex) {
      el.explainCallout.className = "explain-callout indexed";
      el.explainCallout.innerHTML = `<strong>Range Index Accelerated:</strong> Planner selected <code>PropertyRangeSeek</code> for O(log N + K) ordered range scan.`;
    } else if (usesIndex) {
      el.explainCallout.className = "explain-callout indexed";
      el.explainCallout.innerHTML = `<strong>Index Accelerated:</strong> Planner selected <code>PropertyIndexSeek</code> for O(1) secondary property lookup.`;
    } else if (usesLabelScan) {
      el.explainCallout.className = "explain-callout";
      el.explainCallout.innerHTML = `<strong>Tip:</strong> Plan uses <code>LabelScan</code>. Create an <code>EXACT</code> or <code>RANGE</code> index in the left sidebar (e.g. <code>Person</code> + <code>name</code> or <code>score</code>) and click <strong>Explain</strong> again.`;
    } else {
      el.explainCallout.className = "explain-callout";
      el.explainCallout.innerHTML = `<strong>Physical Execution Plan:</strong> Compiled against live store cardinality metadata.`;
    }

    const lines = planText.split("\n");
    el.explainTree.innerHTML = lines.map((line) => {
      if (line.trim() === "---") {
        return `<div class="plan-line"><span class="plan-guide">────────────────────────</span></div>`;
      }
      const match = /^(\s*)([A-Za-z_][A-Za-z0-9_]*)(.*)$/.exec(line);
      if (!match) {
        return `<div class="plan-line"><span class="plan-rest">${escapeHtml(line)}</span></div>`;
      }
      const indentSpaces = match[1].length;
      const depth = Math.floor(indentSpaces / 2);
      const op = match[2];
      let rest = match[3] || "";
      let metricHtml = "";
      const profMatch = /\s+\[rows=(\d+),\s*elapsed_us=(\d+)\]\s*$/.exec(rest);
      if (profMatch) {
        rest = rest.slice(0, profMatch.index);
        const rowsN = Number(profMatch[1]);
        const usN = Number(profMatch[2]);
        metricHtml = `<span class="profile-metrics"><span class="prof-badge prof-rows" title="Actual rows emitted by operator">rows=${rowsN.toLocaleString()}</span><span class="prof-badge prof-time" title="${escapeHtml(formatDurationUs(usN))} operator time">elapsed_us=${usN.toLocaleString()}</span></span>`;
      }
      const guide = depth > 0 ? `${"│  ".repeat(depth - 1)}├─ ` : "";
      const cls = classifyPlanOp(op);
      return `<div class="plan-line"><span class="plan-guide">${guide}</span><span class="plan-op ${cls}">${escapeHtml(op)}</span><span class="plan-rest">${escapeHtml(rest)}</span>${metricHtml}</div>`;
    }).join("");
  }

  // --- JSON Pretty Printer ---
  function highlightJson(obj) {
    const raw = JSON.stringify(obj, null, 2) || "{}";
    const escaped = escapeHtml(raw);
    return escaped.replace(
      /("(\\u[a-zA-Z0-9]{4}|\\[^u]|[^\\"])*"(\s*:)?|\b(true|false|null)\b|-?\d+(?:\.\d*)?(?:[eE][+\-]?\d+)?)/g,
      (token) => {
        if (token.startsWith('"')) {
          if (token.endsWith(":")) return `<span class="j-key">${token}</span>`;
          return `<span class="j-str">${token}</span>`;
        }
        if (token === "true" || token === "false") return `<span class="j-bool">${token}</span>`;
        if (token === "null") return `<span class="j-null">${token}</span>`;
        return `<span class="j-num">${token}</span>`;
      }
    );
  }

  function renderJsonView(obj, metaLabel = "Raw API response") {
    state.lastRawJson = obj;
    el.jsonMeta.textContent = metaLabel;
    el.jsonPre.innerHTML = highlightJson(obj);
  }

  // --- Benchmarks (vs Neo4j) View ---
  async function loadBenchmarks(force = false) {
    if (state.benchmarks && !force) {
      renderBenchmarksView();
      return;
    }
    el.benchContainer.innerHTML = `<div class="panel-placeholder">Loading benchmark baseline…</div>`;
    try {
      const res = await apiRequest("GET", "/api/benchmarks");
      state.benchmarks = res.data;
      renderBenchmarksView();
    } catch (err) {
      el.benchContainer.innerHTML = `<div class="panel-placeholder">Failed to load /api/benchmarks: ${escapeHtml(err.message)}</div>`;
    }
  }

  function renderBenchmarksView() {
    const data = state.benchmarks;
    if (!data || !data.available || !data.baseline) {
      el.benchContainer.innerHTML = `
        <div class="fairness-card">
          <strong>No benchmark baseline found</strong> at <code>${escapeHtml((data && data.path) || "benchmarks/baseline.json")}</code>.<br/>
          Run <code>cargo run --release -p graph-bench -- --compare-neo4j</code> to generate a fresh baseline and Neo4j 5 CE comparison.
        </div>
      `;
      return;
    }

    const base = data.baseline;
    const hw = base.hardware || {};
    const ramGiB = hw.total_ram_bytes ? `${(hw.total_ram_bytes / (1024 ** 3)).toFixed(1)} GiB` : "N/A";
    const neo = data.neo4j_comparison || { available: false, scenarios: {} };
    const metricMode = state.benchMetric;

    const scenariosMap = base.scenarios || {};
    const grouped = new Map();
    for (const cat of CATEGORY_ORDER) grouped.set(cat, []);

    Object.entries(scenariosMap).forEach(([id, rustMetrics]) => {
      const meta = SCENARIO_META[id] || { name: id, category: "Other" };
      if (!grouped.has(meta.category)) grouped.set(meta.category, []);
      grouped.get(meta.category).push({
        id,
        name: meta.name,
        neo4jNote: meta.neo4jNote || null,
        rust: rustMetrics,
        neo4j: neo.scenarios ? neo.scenarios[id] : null,
      });
    });

    let html = `
      <div class="bench-header">
        <div class="bench-hw-grid">
          <span class="hw-pill">CPU: <strong>${escapeHtml(hw.cpu_model || "Unknown")}</strong> (${hw.logical_cores || "?"} cores)</span>
          <span class="hw-pill">RAM: <strong>${ramGiB}</strong></span>
          <span class="hw-pill">Scale: <strong>${escapeHtml(base.scale || "full")}</strong></span>
          <span class="hw-pill">Recorded: <strong>${escapeHtml((base.recorded_at_utc || "").replace("T", " ").replace("Z", " UTC"))}</strong></span>
          ${neo.available ? `<span class="hw-pill">Baseline vs: <strong>${escapeHtml(neo.version || "Neo4j 5 CE")}</strong></span>` : ""}
        </div>
        <div class="bench-controls">
          <div class="seg-group">
            <button class="seg-btn ${metricMode === "throughput" ? "active" : ""}" data-bench-metric="throughput" type="button">Throughput (ops/s)</button>
            <button class="seg-btn ${metricMode === "latency" ? "active" : ""}" data-bench-metric="latency" type="button">Latency p50 / p99 (µs)</button>
          </div>
          <button class="btn btn-secondary btn-xs" id="btn-bench-refresh" type="button">Refresh</button>
        </div>
      </div>

      <div class="fairness-card">
        <strong>Architectural Fairness Note:</strong> ${escapeHtml(data.fairness_note || "")}
      </div>

      <div class="bench-legend">
        <span><span class="bench-swatch swatch-rust"></span><strong>rust-graph-db</strong> (in-process)</span>
        <span><span class="bench-swatch swatch-neo4j"></span><strong>${escapeHtml(neo.version || "Neo4j 5 CE")}</strong> (HTTP client-server)</span>
        <span style="color:var(--text-muted);font-size:11.5px;">Bar widths use log₁₀ scale to keep multi-order-of-magnitude differences clearly readable.</span>
      </div>
    `;

    for (const [category, items] of grouped.entries()) {
      if (!items || items.length === 0) continue;
      html += `<div class="bench-category"><h3 class="bench-cat-title">${escapeHtml(category)}</h3>`;

      for (const item of items) {
        const rustVal = metricMode === "throughput" ? item.rust.ops_per_sec : item.rust.p50_us;
        const neoVal = item.neo4j ? (metricMode === "throughput" ? item.neo4j.ops_per_sec : item.neo4j.p50_us) : null;

        // Log-scaled widths so both 165 ops/s and 14M ops/s render visibly
        const maxVal = Math.max(rustVal || 1, neoVal || 1, 1);
        const logWidth = (v) => {
          if (!v || v <= 0) return 2;
          const denom = Math.log10(maxVal + 1);
          if (denom <= 0) return 100;
          return Math.max(4, Math.min(100, (Math.log10(v + 1) / denom) * 100));
        };

        let ratioHtml = "";
        if (neoVal && neoVal > 0 && rustVal > 0) {
          const factor = metricMode === "throughput" ? (rustVal / neoVal) : (neoVal / rustVal);
          if (factor >= 1.05) {
            const label = factor >= 100 ? `${Math.round(factor).toLocaleString()}× faster` : `${factor.toFixed(1)}× faster`;
            ratioHtml = `<span class="bench-ratio">${label}</span>`;
          }
        }

        const rustMetricStr = metricMode === "throughput"
          ? `${formatOps(item.rust.ops_per_sec)} · p50 ${formatUs(item.rust.p50_us)}`
          : `p50 ${formatUs(item.rust.p50_us)} · p99 ${formatUs(item.rust.p99_us)}`;

        html += `<div class="bench-row">
          <div class="bench-row-top">
            <span class="bench-name">${escapeHtml(item.name)}</span>
            ${ratioHtml}
          </div>
          <div class="bar-line">
            <span class="bar-label">rust-graph-db (in-proc)</span>
            <div class="bar-track"><div class="bar-fill rust" style="width:${logWidth(rustVal).toFixed(1)}%"></div></div>
            <span class="bar-metric">${escapeHtml(rustMetricStr)}</span>
          </div>`;

        if (item.neo4j) {
          const neoMetricStr = metricMode === "throughput"
            ? `${formatOps(item.neo4j.ops_per_sec)} · p50 ${formatUs(item.neo4j.p50_us)}`
            : `p50 ${formatUs(item.neo4j.p50_us)} · p99 ${formatUs(item.neo4j.p99_us)}`;
          html += `<div class="bar-line">
            <span class="bar-label">Neo4j 5 CE (HTTP)</span>
            <div class="bar-track"><div class="bar-fill neo4j" style="width:${logWidth(neoVal).toFixed(1)}%"></div></div>
            <span class="bar-metric">${escapeHtml(neoMetricStr)}</span>
          </div>`;
        } else if (item.neo4jNote || category === "WAL Durability" || category === "Graph Algorithms") {
          const note = item.neo4jNote
            || (category === "Graph Algorithms" ? "N/A (Neo4j CE has no GDS)" : "N/A (embedded WAL durability scenario)");
          html += `<div class="bar-line">
            <span class="bar-label">Neo4j 5 CE (HTTP)</span>
            <span style="color:var(--text-muted);font-size:11.5px;font-style:italic;">${escapeHtml(note)}</span>
            <span class="bar-metric">—</span>
          </div>`;
        }

        html += `</div>`;
      }

      html += `</div>`;
    }

    el.benchContainer.innerHTML = html;

    el.benchContainer.querySelectorAll("[data-bench-metric]").forEach((btn) => {
      btn.addEventListener("click", () => {
        state.benchMetric = btn.getAttribute("data-bench-metric");
        renderBenchmarksView();
      });
    });

    const refreshBtn = document.getElementById("btn-bench-refresh");
    if (refreshBtn) {
      refreshBtn.addEventListener("click", () => loadBenchmarks(true));
    }
  }

  // --- Core API Actions ---
  async function refreshOverview(updateCanvas = false) {
    const res = await apiRequest("GET", "/api/overview");
    if (res.ok) {
      applyOverview(res.data, updateCanvas);
    }
  }

  function showError(msg) {
    el.queryError.hidden = false;
    el.queryErrorText.textContent = msg;
    el.telemetryBadge.className = "telemetry-badge err";
    el.telemetryBadge.textContent = "Error";
  }

  function clearError() {
    el.queryError.hidden = true;
    el.queryErrorText.textContent = "";
  }

  function formatTelemetry(data) {
    const rows = (data.rows || []).length;
    const parts = [`${rows} row${rows === 1 ? "" : "s"}`, formatDurationUs(data.elapsed_us)];
    const s = data.stats || {};
    const muts = [];
    if (s.nodes_created) muts.push(`+${s.nodes_created} nodes`);
    if (s.edges_created) muts.push(`+${s.edges_created} edges`);
    if (s.properties_set) muts.push(`~${s.properties_set} props`);
    if (s.labels_added) muts.push(`+${s.labels_added} labels`);
    if (s.nodes_deleted) muts.push(`-${s.nodes_deleted} nodes`);
    if (s.edges_deleted) muts.push(`-${s.edges_deleted} edges`);
    if (muts.length > 0) parts.push(muts.join(" / "));
    return parts.join(" · ");
  }

  // --- $ Params Drawer & Validation ---
  function setParamsDrawerOpen(open) {
    state.paramsOpen = Boolean(open);
    el.paramsDrawer.hidden = !state.paramsOpen;
    el.btnToggleParams.classList.toggle("active", state.paramsOpen);
    el.btnToggleParams.setAttribute("aria-expanded", state.paramsOpen ? "true" : "false");
  }

  function parseParamsEditor() {
    const raw = (el.paramsInput.value || "").trim();
    if (!raw) {
      return { ok: true, params: {}, count: 0 };
    }
    let parsed;
    try {
      parsed = JSON.parse(raw);
    } catch (err) {
      return { ok: false, error: `Invalid JSON: ${err.message}` };
    }
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
      return { ok: false, error: "Params must be a JSON object (e.g. {\"name\": \"Ada\"})" };
    }
    const keys = Object.keys(parsed);
    for (let i = 0; i < keys.length; i += 1) {
      const k = keys[i];
      const err = validateParamValue(parsed[k], `$${k}`);
      if (err) return { ok: false, error: err };
    }
    return { ok: true, params: parsed, count: keys.length };
  }

  function validateParamsUi() {
    const res = parseParamsEditor();
    if (res.ok) {
      el.paramsValidation.className = "params-validation ok";
      el.paramsValidation.textContent = `Valid JSON · ${res.count} param${res.count === 1 ? "" : "s"}`;
      if (res.count > 0) {
        el.paramsStatusDot.hidden = false;
        el.paramsStatusDot.className = "params-count-dot";
        el.paramsStatusDot.textContent = String(res.count);
      } else {
        el.paramsStatusDot.hidden = true;
      }
    } else {
      el.paramsValidation.className = "params-validation err";
      el.paramsValidation.textContent = res.error;
      el.paramsStatusDot.hidden = false;
      el.paramsStatusDot.className = "params-count-dot err";
      el.paramsStatusDot.textContent = "!";
    }
    return res;
  }

  function setParamsEditor(obj, openDrawer = true) {
    el.paramsInput.value = JSON.stringify(obj || {}, null, 2);
    validateParamsUi();
    if (openDrawer) setParamsDrawerOpen(true);
  }

  function setQueryButtonsDisabled(disabled) {
    el.btnRun.disabled = disabled;
    el.btnExplain.disabled = disabled;
    el.btnProfile.disabled = disabled;
    el.sidebarPresets.querySelectorAll(".preset-btn").forEach((btn) => {
      btn.disabled = disabled;
    });
  }

  function buildCypherPayload(cypher, overrideParams) {
    if (overrideParams !== undefined) {
      return Object.keys(overrideParams).length > 0 ? { cypher, params: overrideParams } : { cypher };
    }
    const parsed = validateParamsUi();
    if (!parsed.ok) {
      setParamsDrawerOpen(true);
      showError(`Invalid $params JSON: ${parsed.error}`);
      return null;
    }
    return parsed.count > 0 ? { cypher, params: parsed.params } : { cypher };
  }

  async function runCypher(overrideCypher, overrideParams) {
    if (state.queryInFlight) return;
    if (overrideCypher !== undefined) {
      el.cypherInput.value = overrideCypher;
      autoResizeEditor();
    }
    if (overrideParams !== undefined) {
      setParamsEditor(overrideParams, true);
    }
    const cypher = el.cypherInput.value.trim();
    if (!cypher) {
      showError("Please enter a Cypher query.");
      return;
    }
    const payload = buildCypherPayload(cypher, overrideParams);
    if (!payload) return;

    clearError();
    state.queryInFlight = true;
    setQueryButtonsDisabled(true);
    try {
      const res = await apiRequest("POST", "/api/query", payload);
      renderJsonView(res.data, `POST /api/query · HTTP ${res.status}`);

      if (!res.ok || !res.data.ok) {
        showError(res.data.error || "Query failed");
        return;
      }

      pushHistory(cypher);
      state.lastQueryResp = res.data;
      state.tableSort = { col: -1, asc: true };

      const hasProfile = Boolean(res.data.profile);
      el.telemetryBadge.className = "telemetry-badge ok";
      el.telemetryBadge.textContent = hasProfile
        ? `PROFILE · ${formatTelemetry(res.data)}`
        : formatTelemetry(res.data);

      renderTableView(res.data);
      if (hasProfile) {
        renderExplainView(res.data.profile, true);
      } else {
        renderExplainView(res.data.plan || "", false);
      }

      const s = res.data.stats || {};
      const mutated = Boolean(
        s.nodes_created || s.edges_created || s.nodes_deleted || s.edges_deleted || s.labels_added || s.properties_set
      );
      const schemaChanged = Boolean(res.data.schema_changed)
        || /\b(CREATE|DROP)\s+(?:RANGE\s+)?(?:INDEX|CONSTRAINT)\b/i.test(cypher);
      const isExplainResult = !hasProfile
        && Array.isArray(res.data.columns)
        && res.data.columns.length === 1
        && res.data.columns[0] === "plan"
        && Array.isArray(res.data.rows)
        && res.data.rows.length === 1;
      const hasGraph = Boolean(res.data.graph && (res.data.graph.nodes || []).length > 0);
      const overlay = hasGraph ? extractAnalyticsOverlay(res.data) : null;

      if (hasGraph) {
        renderGraphPayload(res.data.graph, overlay);
        if (hasProfile || isExplainResult) {
          switchTab("explain");
        } else if (state.activeTab === "explain" || state.activeTab === "benchmarks" || overlay) {
          switchTab("graph");
        }
      } else {
        // Clear stale graph badge & canvas when a scalar/aggregate query returns 0 entities
        if (!mutated && !isExplainResult) {
          renderGraphPayload({ nodes: [], edges: [] }, null);
        }
        if (hasProfile || isExplainResult) {
          switchTab("explain");
        } else if (state.activeTab === "graph" && (res.data.columns || []).length > 0) {
          switchTab("table");
        }
      }

      // Refresh /api/overview when the query mutated graph data, indexes, range indexes, or constraints
      if (mutated || schemaChanged) {
        await refreshOverview(mutated && !hasGraph);
      }
    } catch (err) {
      showError(`Network error: ${err.message}`);
    } finally {
      state.queryInFlight = false;
      setQueryButtonsDisabled(false);
    }
  }

  async function runExplain(overrideCypher, overrideParams) {
    if (state.queryInFlight) return;
    if (overrideCypher !== undefined) {
      el.cypherInput.value = overrideCypher;
      autoResizeEditor();
    }
    if (overrideParams !== undefined) {
      setParamsEditor(overrideParams, true);
    }
    const cypher = el.cypherInput.value.trim();
    if (!cypher) {
      showError("Please enter a Cypher query to explain.");
      return;
    }
    const payload = buildCypherPayload(cypher, overrideParams);
    if (!payload) return;

    clearError();
    state.queryInFlight = true;
    setQueryButtonsDisabled(true);
    try {
      const res = await apiRequest("POST", "/api/explain", payload);
      renderJsonView(res.data, `POST /api/explain · HTTP ${res.status}`);
      if (!res.ok || !res.data.ok) {
        showError(res.data.error || "Explain failed");
        return;
      }
      el.telemetryBadge.className = "telemetry-badge ok";
      el.telemetryBadge.textContent = "EXPLAIN plan ready";
      renderExplainView(res.data.plan, false);
      switchTab("explain");
    } catch (err) {
      showError(`Network error: ${err.message}`);
    } finally {
      state.queryInFlight = false;
      setQueryButtonsDisabled(false);
    }
  }

  async function runProfile(overrideCypher, overrideParams) {
    if (state.queryInFlight) return;
    if (overrideCypher !== undefined) {
      el.cypherInput.value = overrideCypher;
      autoResizeEditor();
    }
    if (overrideParams !== undefined) {
      setParamsEditor(overrideParams, true);
    }
    const cypher = el.cypherInput.value.trim();
    if (!cypher) {
      showError("Please enter a Cypher query to profile.");
      return;
    }
    const payload = buildCypherPayload(cypher, overrideParams);
    if (!payload) return;

    clearError();
    state.queryInFlight = true;
    setQueryButtonsDisabled(true);
    try {
      const res = await apiRequest("POST", "/api/profile", payload);
      renderJsonView(res.data, `POST /api/profile · HTTP ${res.status}`);
      if (!res.ok || !res.data.ok) {
        showError(res.data.error || "Profile failed");
        return;
      }

      pushHistory(cypher);
      state.lastQueryResp = res.data;
      state.tableSort = { col: -1, asc: true };

      el.telemetryBadge.className = "telemetry-badge ok";
      el.telemetryBadge.textContent = `PROFILE · ${formatTelemetry(res.data)}`;

      renderTableView(res.data);
      renderExplainView(res.data.profile || "", true);

      const s = res.data.stats || {};
      const mutated = Boolean(
        s.nodes_created || s.edges_created || s.nodes_deleted || s.edges_deleted || s.labels_added || s.properties_set
      );
      const schemaChanged = Boolean(res.data.schema_changed)
        || /\b(CREATE|DROP)\s+(?:RANGE\s+)?(?:INDEX|CONSTRAINT)\b/i.test(cypher);
      const hasGraph = Boolean(res.data.graph && (res.data.graph.nodes || []).length > 0);
      if (hasGraph) {
        renderGraphPayload(res.data.graph, extractAnalyticsOverlay(res.data));
      } else if (!mutated) {
        renderGraphPayload({ nodes: [], edges: [] }, null);
      }

      switchTab("explain");

      if (mutated || schemaChanged) {
        await refreshOverview(mutated && !hasGraph);
      }
    } catch (err) {
      showError(`Network error: ${err.message}`);
    } finally {
      state.queryInFlight = false;
      setQueryButtonsDisabled(false);
    }
  }

  async function compactWal() {
    el.btnCompact.disabled = true;
    try {
      const res = await apiRequest("POST", "/api/compact");
      renderJsonView(res.data, `POST /api/compact · HTTP ${res.status}`);
      if (!res.ok || !res.data.ok) {
        toast(res.data.error || "WAL compaction failed", "err");
        return;
      }
      const st = res.data.stats || {};
      const before = Number(st.bytes_before || 0);
      const after = Number(st.bytes_after || 0);
      const pct = before > 0 ? ` (${(((before - after) / before) * 100).toFixed(1)}% saved)` : "";
      toast(`WAL compacted: ${formatBytes(before)} → ${formatBytes(after)}${pct} · ${st.live_nodes || 0}N / ${st.live_edges || 0}E`);
      await refreshOverview(false);
    } catch (err) {
      toast(`Compaction failed: ${err.message}`, "err");
    } finally {
      el.btnCompact.disabled = false;
    }
  }

  // --- One-Click Exports (PNG & RFC-4180 CSV) ---
  function exportCanvasPng() {
    if (!viewport.nodes || viewport.nodes.length === 0) {
      toast("No graph entities on canvas to export", "err");
      return;
    }
    try {
      const dataUrl = viewport.exportPngDataUrl();
      const link = document.createElement("a");
      link.href = dataUrl;
      link.download = "rust-graph-studio.png";
      document.body.appendChild(link);
      link.click();
      link.remove();
      toast("Exported rust-graph-studio.png");
    } catch (err) {
      toast(`PNG export failed: ${err.message}`, "err");
    }
  }

  function exportTableCsv() {
    const resp = state.lastQueryResp;
    if (!resp || !resp.columns || resp.columns.length === 0) {
      toast("No tabular query results to export", "err");
      return;
    }
    const cols = resp.columns;
    const rows = resp.rows || [];
    const lines = [cols.map(csvEscape).join(",")];
    for (let i = 0; i < rows.length; i += 1) {
      const row = rows[i] || [];
      lines.push(cols.map((_, cIdx) => csvEscape(cellToCsvString(row[cIdx]))).join(","));
    }
    const csv = `${lines.join("\r\n")}\r\n`;
    const blob = new Blob([csv], { type: "text/csv;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = "rust-graph-studio-results.csv";
    document.body.appendChild(link);
    link.click();
    link.remove();
    window.setTimeout(() => URL.revokeObjectURL(url), 1000);
    toast(`Exported ${rows.length} row${rows.length === 1 ? "" : "s"} to CSV`);
  }

  // --- Visual + Node / + Edge Create Modal ---
  function getKnownNodesMap() {
    const map = new Map();
    if (state.overview && state.overview.graph && Array.isArray(state.overview.graph.nodes)) {
      for (const n of state.overview.graph.nodes) map.set(n.id, n);
    }
    for (const n of viewport.nodes) map.set(n.id, n);
    return map;
  }

  function refreshNodeDatalist() {
    const map = getKnownNodesMap();
    const sorted = Array.from(map.values()).sort((a, b) => a.id - b.id);
    el.nodeIdDatalist.innerHTML = sorted.map((n) => {
      const lbl = (n.labels && n.labels.length > 0) ? `:${n.labels.join(":")}` : "Unlabeled";
      return `<option value="${n.id}" label="#${n.id} — ${escapeHtml(nodeDisplayTitle(n))} (${escapeHtml(lbl)})"></option>`;
    }).join("");
  }

  function updateEdgeEndpointPreview(inputEl, previewEl) {
    const raw = (inputEl.value || "").trim();
    if (!raw || !/^\d+$/.test(raw)) {
      previewEl.textContent = "Pick or enter an existing node ID";
      return;
    }
    const id = Number(raw);
    const node = getKnownNodesMap().get(id);
    if (node) {
      const lbl = (node.labels && node.labels.length > 0) ? `:${node.labels.join(":")}` : "Unlabeled";
      previewEl.textContent = `#${id} · ${nodeDisplayTitle(node)} (${lbl})`;
    } else {
      previewEl.textContent = `Node #${id} (not in preview — will match in store)`;
    }
  }

  function switchCreateModalMode(mode) {
    const isNode = mode === "node";
    el.createTabNode.classList.toggle("active", isNode);
    el.createTabEdge.classList.toggle("active", !isNode);
    el.formCreateNode.hidden = !isNode;
    el.formCreateEdge.hidden = isNode;
    el.modalCreateTitle.textContent = isNode ? "Create Node" : "Create Relationship";
    el.createNodeError.hidden = true;
    el.createEdgeError.hidden = true;
    if (!isNode) {
      refreshNodeDatalist();
      updateEdgeEndpointPreview(el.createEdgeSrc, el.createEdgeSrcPreview);
      updateEdgeEndpointPreview(el.createEdgeDst, el.createEdgeDstPreview);
    }
  }

  function openCreateModal(mode = "node", prefillSrcId = null) {
    el.modalCreate.hidden = false;
    if (mode === "edge") {
      if (prefillSrcId !== null && prefillSrcId !== undefined) {
        el.createEdgeSrc.value = String(prefillSrcId);
      } else if (viewport.selected && viewport.selected.kind === "node") {
        el.createEdgeSrc.value = String(viewport.selected.data.id);
      }
    }
    switchCreateModalMode(mode);
    window.requestAnimationFrame(() => {
      if (mode === "node") el.createNodeLabels.focus();
      else if (el.createEdgeSrc.value) el.createEdgeDst.focus();
      else el.createEdgeSrc.focus();
    });
  }

  function closeModal(modalEl) {
    if (modalEl) modalEl.hidden = true;
  }

  function parseModalPropsJson(rawText) {
    const trimmed = (rawText || "").trim();
    if (!trimmed) return { ok: true, props: {} };
    let parsed;
    try {
      parsed = JSON.parse(trimmed);
    } catch (err) {
      return { ok: false, error: `Invalid properties JSON: ${err.message}` };
    }
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
      return { ok: false, error: "Properties must be a JSON object (e.g. {\"name\": \"Ada\"})" };
    }
    for (const [k, v] of Object.entries(parsed)) {
      const err = validateParamValue(v, k);
      if (err) return { ok: false, error: err };
    }
    return { ok: true, props: parsed };
  }

  async function submitCreateNode(evt) {
    evt.preventDefault();
    el.createNodeError.hidden = true;
    const rawLabels = el.createNodeLabels.value
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    if (rawLabels.length === 0) {
      el.createNodeError.textContent = "Please provide at least one node label.";
      el.createNodeError.hidden = false;
      return;
    }
    const parsedProps = parseModalPropsJson(el.createNodeProps.value);
    if (!parsedProps.ok) {
      el.createNodeError.textContent = parsedProps.error;
      el.createNodeError.hidden = false;
      return;
    }

    const labelClause = rawLabels.map((l) => `:${escapeCypherIdent(l)}`).join("");
    const propEntries = Object.entries(parsedProps.props);
    const params = {};
    const propPairs = propEntries.map(([k, v], idx) => {
      const pName = `p${idx}`;
      params[pName] = v;
      return `${escapeCypherIdent(k)}: $${pName}`;
    });
    const propsClause = propPairs.length > 0 ? ` {${propPairs.join(", ")}}` : "";
    const cypher = `CREATE (n${labelClause}${propsClause}) RETURN n`;

    try {
      const res = await apiRequest("POST", "/api/query", { cypher, params });
      renderJsonView(res.data, `POST /api/query (create node) · HTTP ${res.status}`);
      if (!res.ok || !res.data.ok) {
        el.createNodeError.textContent = res.data.error || "Failed to create node";
        el.createNodeError.hidden = false;
        return;
      }
      closeModal(el.modalCreate);
      mergeGraphPayload(res.data.graph, null);
      const created = res.data.graph && res.data.graph.nodes && res.data.graph.nodes[0];
      if (created) {
        viewport.selectNodeById(created.id);
        toast(`Created node #${created.id} (${nodeDisplayTitle(created)})`);
      } else {
        toast("Created new node");
      }
      await refreshOverview(false);
    } catch (err) {
      el.createNodeError.textContent = `Network error: ${err.message}`;
      el.createNodeError.hidden = false;
    }
  }

  async function submitCreateEdge(evt) {
    evt.preventDefault();
    el.createEdgeError.hidden = true;
    const srcRaw = el.createEdgeSrc.value.trim();
    const dstRaw = el.createEdgeDst.value.trim();
    const relType = el.createEdgeType.value.trim();

    if (!/^\d+$/.test(srcRaw) || !/^\d+$/.test(dstRaw)) {
      el.createEdgeError.textContent = "Source and Target Node IDs must be non-negative integers.";
      el.createEdgeError.hidden = false;
      return;
    }
    if (!relType) {
      el.createEdgeError.textContent = "Relationship type must not be empty.";
      el.createEdgeError.hidden = false;
      return;
    }
    const parsedProps = parseModalPropsJson(el.createEdgeProps.value);
    if (!parsedProps.ok) {
      el.createEdgeError.textContent = parsedProps.error;
      el.createEdgeError.hidden = false;
      return;
    }

    const srcId = Number(srcRaw);
    const dstId = Number(dstRaw);
    const params = { src: srcId, dst: dstId };
    const propPairs = Object.entries(parsedProps.props).map(([k, v], idx) => {
      const pName = `p${idx}`;
      params[pName] = v;
      return `${escapeCypherIdent(k)}: $${pName}`;
    });
    const propsClause = propPairs.length > 0 ? ` {${propPairs.join(", ")}}` : "";
    const cypher = `MATCH (a), (b) WHERE id(a) = $src AND id(b) = $dst CREATE (a)-[r:${escapeCypherIdent(relType)}${propsClause}]->(b) RETURN a, r, b`;

    try {
      const res = await apiRequest("POST", "/api/query", { cypher, params });
      renderJsonView(res.data, `POST /api/query (create edge) · HTTP ${res.status}`);
      if (!res.ok || !res.data.ok) {
        el.createEdgeError.textContent = res.data.error || "Failed to create edge";
        el.createEdgeError.hidden = false;
        return;
      }
      if (!res.data.stats || res.data.stats.edges_created === 0) {
        el.createEdgeError.textContent = `Could not find both nodes #${srcId} and #${dstId} in the store.`;
        el.createEdgeError.hidden = false;
        return;
      }
      closeModal(el.modalCreate);
      mergeGraphPayload(res.data.graph, srcId);
      toast(`Created :${relType} edge (#${srcId} → #${dstId})`);
      await refreshOverview(false);
    } catch (err) {
      el.createEdgeError.textContent = `Network error: ${err.message}`;
      el.createEdgeError.hidden = false;
    }
  }

  // --- Searchable Cypher Reference Modal ---
  function openRefModal() {
    el.modalRef.hidden = false;
    renderRefList();
    window.requestAnimationFrame(() => el.refSearch.focus());
  }

  function renderRefList() {
    const q = (state.refQuery || "").trim().toLowerCase();
    const cat = state.refCategory;
    const filtered = CYPHER_REFERENCE.filter((entry) => {
      if (cat !== "all" && entry.kind !== cat) return false;
      if (!q) return true;
      return (
        entry.name.toLowerCase().includes(q) ||
        entry.group.toLowerCase().includes(q) ||
        entry.desc.toLowerCase().includes(q) ||
        entry.snippet.toLowerCase().includes(q)
      );
    });

    el.refSummary.textContent = `Showing ${filtered.length} of ${CYPHER_REFERENCE.length} entries · 72 Keywords · 11 Aggregations · 57 Functions · 11 Procedures`;
    if (filtered.length === 0) {
      el.refList.innerHTML = `<div class="panel-placeholder" style="grid-column:1/-1;">No matching Cypher keywords, aggregations, functions, or procedures for &ldquo;${escapeHtml(q)}&rdquo;.</div>`;
      return;
    }

    el.refList.innerHTML = filtered.map((entry) => {
      const idx = CYPHER_REFERENCE.indexOf(entry);
      return `<div class="ref-card">
        <div class="ref-card-top">
          <span class="ref-name">${escapeHtml(entry.name)}</span>
          <span class="ref-badge ${entry.kind}">${escapeHtml(entry.kind)}</span>
        </div>
        <div class="ref-desc">${escapeHtml(entry.desc)}</div>
        <div class="ref-card-footer">
          <span class="ref-group">${escapeHtml(entry.group)}</span>
          <button class="ref-try-btn" data-ref-try="${idx}" type="button">${entry.readOnly ? "Try ▶" : "Load"}</button>
        </div>
      </div>`;
    }).join("");
  }

  async function seedDemo() {
    clearError();
    el.btnSeed.disabled = true;
    try {
      const res = await apiRequest("POST", "/api/seed");
      renderJsonView(res.data, `POST /api/seed · HTTP ${res.status}`);
      if (!res.ok) {
        toast(res.data.error || "Failed to load demo graph", "err");
        return;
      }
      applyOverview(res.data, true);
      switchTab("graph");
      el.telemetryBadge.className = "telemetry-badge ok";
      el.telemetryBadge.textContent = `Demo loaded · +${res.data.seeded_nodes} nodes / +${res.data.seeded_edges} edges`;
      toast(`Loaded Tech & Movies demo (${res.data.seeded_nodes} nodes, ${res.data.seeded_edges} edges)`);
    } catch (err) {
      toast(`Seed failed: ${err.message}`, "err");
    } finally {
      el.btnSeed.disabled = false;
    }
  }

  async function clearGraph() {
    if (!el.btnClear.classList.contains("armed")) {
      el.btnClear.classList.add("armed");
      el.btnClearLabel.textContent = "Confirm Clear?";
      window.clearTimeout(state.clearArmedTimer);
      state.clearArmedTimer = window.setTimeout(() => {
        el.btnClear.classList.remove("armed");
        el.btnClearLabel.textContent = "Clear";
      }, 3500);
      return;
    }

    window.clearTimeout(state.clearArmedTimer);
    el.btnClear.classList.remove("armed");
    el.btnClearLabel.textContent = "Clear";
    clearError();

    try {
      const res = await apiRequest("POST", "/api/clear");
      renderJsonView(res.data, `POST /api/clear · HTTP ${res.status}`);
      if (!res.ok) {
        toast(res.data.error || "Failed to clear store", "err");
        return;
      }
      applyOverview(res.data, true);
      state.lastQueryResp = null;
      renderTableView(null);
      el.telemetryBadge.className = "telemetry-badge ok";
      el.telemetryBadge.textContent = "Graph cleared";
      toast("Cleared all nodes and edges");
    } catch (err) {
      toast(`Clear failed: ${err.message}`, "err");
    }
  }

  // --- Wire UI Event Listeners ---
  function bindUi() {
    if (state.uiBound) return;
    state.uiBound = true;

    // Tabs
    document.querySelectorAll(".tab-btn").forEach((btn) => {
      btn.addEventListener("click", () => switchTab(btn.dataset.tab));
    });

    // Top bar buttons
    el.btnTheme.addEventListener("click", () => {
      const current = document.documentElement.getAttribute("data-theme");
      applyTheme(current === "dark" ? "light" : "dark");
    });
    el.btnSeed.addEventListener("click", seedDemo);
    el.btnEmptySeed.addEventListener("click", seedDemo);
    el.btnClear.addEventListener("click", clearGraph);
    el.btnFlush.addEventListener("click", async () => {
      const res = await apiRequest("POST", "/api/flush");
      if (res.ok) {
        toast("WAL flushed to disk");
        await refreshOverview(false);
      } else {
        toast(res.data.error || "Flush failed", "err");
      }
    });
    el.btnCompact.addEventListener("click", compactWal);
    el.btnRef.addEventListener("click", openRefModal);

    // Editor controls & $ Params drawer
    el.btnToggleParams.addEventListener("click", () => {
      setParamsDrawerOpen(!state.paramsOpen);
      if (state.paramsOpen) el.paramsInput.focus();
    });
    el.paramsInput.addEventListener("input", validateParamsUi);
    el.btnParamsClear.addEventListener("click", () => {
      el.paramsInput.value = "{}";
      validateParamsUi();
    });

    el.btnRun.addEventListener("click", () => runCypher());
    el.btnExplain.addEventListener("click", () => runExplain());
    el.btnProfile.addEventListener("click", () => runProfile());
    el.cypherInput.addEventListener("input", autoResizeEditor);
    el.cypherInput.addEventListener("keydown", (evt) => {
      if ((evt.metaKey || evt.ctrlKey) && evt.key === "Enter") {
        evt.preventDefault();
        if (evt.altKey) runProfile();
        else if (evt.shiftKey) runExplain();
        else runCypher();
      } else if (evt.key === "Tab") {
        evt.preventDefault();
        const start = el.cypherInput.selectionStart;
        const end = el.cypherInput.selectionEnd;
        const val = el.cypherInput.value;
        el.cypherInput.value = `${val.slice(0, start)}  ${val.slice(end)}`;
        el.cypherInput.selectionStart = start + 2;
        el.cypherInput.selectionEnd = start + 2;
      }
    });

    el.historySelect.addEventListener("change", () => {
      const idx = el.historySelect.value;
      if (idx === "") return;
      const query = state.history[Number(idx)];
      if (query) {
        el.cypherInput.value = query;
        autoResizeEditor();
      }
      el.historySelect.value = "";
    });

    // Sidebar clicks (delegated)
    el.sidebarLabels.addEventListener("click", (evt) => {
      const btn = evt.target.closest("[data-label]");
      if (!btn) return;
      const label = btn.getAttribute("data-label");
      runCypher(`MATCH (n:\`${label}\`) RETURN n LIMIT 50`);
    });

    el.sidebarReltypes.addEventListener("click", (evt) => {
      const btn = evt.target.closest("[data-rel]");
      if (!btn) return;
      const rel = btn.getAttribute("data-rel");
      runCypher(`MATCH (a)-[r:\`${rel}\`]->(b) RETURN a, r, b LIMIT 50`);
    });

    el.sidebarIndexes.addEventListener("click", async (evt) => {
      const btn = evt.target.closest("[data-drop-label]");
      if (!btn) return;
      const kind = btn.getAttribute("data-schema-kind") || "exact";
      const label = btn.getAttribute("data-drop-label");
      const property = btn.getAttribute("data-drop-prop");
      if (kind === "unique") {
        const res = await apiRequest("DELETE", "/api/constraints", { label, property });
        renderJsonView(res.data, `DELETE /api/constraints · HTTP ${res.status}`);
        if (res.ok) {
          state.schema.constraints = res.data.constraints || [];
          renderSchema();
          toast(`Dropped UNIQUE constraint (:${label} {${property}})`);
        } else {
          toast(res.data.error || "Failed to drop constraint", "err");
        }
        return;
      }
      const res = await apiRequest("DELETE", "/api/indexes", { label, property, kind });
      renderJsonView(res.data, `DELETE /api/indexes (${kind}) · HTTP ${res.status}`);
      if (res.ok) {
        state.schema.indexes = res.data.indexes || [];
        state.schema.range_indexes = res.data.range_indexes || [];
        renderSchema();
        toast(`Dropped ${kind.toUpperCase()} index (:${label} {${property}})`);
      } else {
        toast(res.data.error || "Failed to drop index", "err");
      }
    });

    el.formCreateIndex.addEventListener("submit", async (evt) => {
      evt.preventDefault();
      const kind = (el.idxKind && el.idxKind.value) || "exact";
      const label = el.idxLabel.value.trim();
      const property = el.idxProp.value.trim();
      if (!label || !property) return;

      if (kind === "unique") {
        const res = await apiRequest("POST", "/api/constraints", { label, property });
        renderJsonView(res.data, `POST /api/constraints · HTTP ${res.status}`);
        if (res.ok) {
          el.idxLabel.value = "";
          el.idxProp.value = "";
          state.schema.constraints = res.data.constraints || [];
          renderSchema();
          toast(`Created UNIQUE constraint (:${label} {${property}})`);
        } else {
          toast(res.data.error || "Failed to create unique constraint", "err");
        }
        return;
      }

      const res = await apiRequest("POST", "/api/indexes", { label, property, kind });
      renderJsonView(res.data, `POST /api/indexes (${kind}) · HTTP ${res.status}`);
      if (res.ok) {
        el.idxLabel.value = "";
        el.idxProp.value = "";
        state.schema.indexes = res.data.indexes || [];
        state.schema.range_indexes = res.data.range_indexes || [];
        renderSchema();
        toast(`Created ${kind.toUpperCase()} index (:${label} {${property}})`);
      } else {
        toast(res.data.error || "Failed to create index", "err");
      }
    });

    el.sidebarPresets.addEventListener("click", (evt) => {
      const btn = evt.target.closest("[data-preset]");
      if (!btn || btn.disabled || state.queryInFlight) return;
      evt.preventDefault();
      const idx = Number(btn.getAttribute("data-preset"));
      const preset = CYPHER_PRESETS[idx];
      if (!preset) return;

      // Prevent accidental double-click / duplicate synthetic firing on the same preset
      const now = (typeof performance !== "undefined" && performance.now) ? performance.now() : Date.now();
      if (state.lastPresetTrigger.idx === idx && (now - state.lastPresetTrigger.ts) < 300) {
        return;
      }
      state.lastPresetTrigger = { idx, ts: now };

      if (preset.mode === "explain") {
        runExplain(preset.cypher, preset.params);
      } else if (preset.mode === "profile") {
        runProfile(preset.cypher, preset.params);
      } else {
        runCypher(preset.cypher, preset.params);
      }
    });

    if (el.btnClearOverlay) {
      el.btnClearOverlay.addEventListener("click", () => {
        viewport.setAnalyticsOverlay(null);
        syncGraphHud();
      });
    }

    // Graph toolbar controls
    el.btnZoomIn.addEventListener("click", () => viewport.zoomBy(1.2));
    el.btnZoomOut.addEventListener("click", () => viewport.zoomBy(0.82));
    el.btnFit.addEventListener("click", () => viewport.fitView());
    el.btnPhysics.addEventListener("click", () => {
      const next = !viewport.physicsRunning;
      viewport.setPhysicsRunning(next);
      el.btnPhysics.textContent = next ? "Pause" : "Resume";
      el.btnPhysics.classList.toggle("active", !next);
    });
    el.btnRelayout.addEventListener("click", () => {
      if (!viewport.physicsRunning) {
        viewport.setPhysicsRunning(true);
        el.btnPhysics.textContent = "Pause";
        el.btnPhysics.classList.remove("active");
      }
      viewport.reheat(1.0);
    });
    el.btnOpenCreateNode.addEventListener("click", () => openCreateModal("node"));
    el.btnOpenCreateEdge.addEventListener("click", () => openCreateModal("edge"));
    el.btnExportPng.addEventListener("click", exportCanvasPng);
    el.btnExportCsv.addEventListener("click", exportTableCsv);

    el.btnInspectorClose.addEventListener("click", () => {
      viewport.selected = null;
      renderInspector(null);
      viewport.render();
    });

    // Create Node / Edge modal listeners
    el.btnModalCreateClose.addEventListener("click", () => closeModal(el.modalCreate));
    el.createTabNode.addEventListener("click", () => switchCreateModalMode("node"));
    el.createTabEdge.addEventListener("click", () => switchCreateModalMode("edge"));
    el.formCreateNode.addEventListener("submit", submitCreateNode);
    el.formCreateEdge.addEventListener("submit", submitCreateEdge);
    el.createEdgeSrc.addEventListener("input", () => updateEdgeEndpointPreview(el.createEdgeSrc, el.createEdgeSrcPreview));
    el.createEdgeDst.addEventListener("input", () => updateEdgeEndpointPreview(el.createEdgeDst, el.createEdgeDstPreview));

    // Reference modal listeners
    el.btnModalRefClose.addEventListener("click", () => closeModal(el.modalRef));
    el.refSearch.addEventListener("input", () => {
      state.refQuery = el.refSearch.value;
      renderRefList();
    });
    el.refFilterBar.addEventListener("click", (evt) => {
      const btn = evt.target.closest("[data-ref-cat]");
      if (!btn) return;
      state.refCategory = btn.getAttribute("data-ref-cat") || "all";
      el.refFilterBar.querySelectorAll("[data-ref-cat]").forEach((b) => {
        b.classList.toggle("active", b === btn);
      });
      renderRefList();
    });
    el.refList.addEventListener("click", (evt) => {
      const btn = evt.target.closest("[data-ref-try]");
      if (!btn) return;
      const entry = CYPHER_REFERENCE[Number(btn.getAttribute("data-ref-try"))];
      if (!entry) return;
      closeModal(el.modalRef);
      el.cypherInput.value = entry.snippet;
      autoResizeEditor();
      if (entry.readOnly) {
        runCypher(entry.snippet);
      } else {
        el.cypherInput.focus();
        toast(`Loaded ${entry.name} snippet into editor`);
      }
    });

    // Shared modal backdrop & Escape closing
    document.querySelectorAll("[data-close-modal]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const target = document.getElementById(btn.getAttribute("data-close-modal"));
        closeModal(target);
      });
    });
    [el.modalCreate, el.modalRef].forEach((modal) => {
      modal.addEventListener("click", (evt) => {
        if (evt.target === modal) closeModal(modal);
      });
    });
    document.addEventListener("keydown", (evt) => {
      if (evt.key === "Escape") {
        closeModal(el.modalCreate);
        closeModal(el.modalRef);
      }
    });

    // Copy JSON
    el.btnCopyJson.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(JSON.stringify(state.lastRawJson, null, 2));
        el.btnCopyJson.textContent = "Copied!";
        window.setTimeout(() => { el.btnCopyJson.textContent = "Copy JSON"; }, 1600);
      } catch (_) {
        toast("Clipboard unavailable", "err");
      }
    });

    // ResizeObserver for crisp canvas resizing
    if (typeof ResizeObserver !== "undefined") {
      const ro = new ResizeObserver(() => viewport.resize());
      ro.observe(document.getElementById("graph-stage"));
    } else {
      window.addEventListener("resize", () => viewport.resize());
    }
  }

  // --- Bootstrap ---
  async function init() {
    initTheme();
    loadHistory();
    renderPresets();
    validateParamsUi();
    autoResizeEditor();
    bindUi();

    try {
      const health = await apiRequest("GET", "/api/health");
      if (health.ok && health.data.version) {
        el.versionPill.textContent = `v${health.data.version}`;
      }
      await refreshOverview(true);
    } catch (err) {
      showError(`Cannot reach Rust Graph Studio backend: ${err.message}`);
    }
  }

  init();
})();
