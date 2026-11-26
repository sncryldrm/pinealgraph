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

  function colorForLabel(label) {
    if (!label) return "#64748b";
    if (LABEL_COLORS[label]) return LABEL_COLORS[label];
    let hash = 0;
    for (let i = 0; i < label.length; i += 1) {
      hash = ((hash << 5) - hash + label.charCodeAt(i)) | 0;
    }
    return FALLBACK_PALETTE[Math.abs(hash) % FALLBACK_PALETTE.length];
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

  // --- Quick Cypher Presets (Basic + Advanced Phase 3 Cypher) ---
  const CYPHER_PRESETS = [
    {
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
  ];

  // --- Scenario display metadata for Benchmarks view ---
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
    query_optional_match: { name: "OPTIONAL MATCH + COALESCE (10k graph)", category: "Cypher Advanced" },
    query_with_aggregation: { name: "WITH + Aggregation (10k graph)", category: "Cypher Advanced" },
    query_unwind_case: { name: "UNWIND + CASE (200 items, LIMIT 50)", category: "Cypher Advanced" },
    query_shortest_path: { name: "shortestPath BFS 1..5 (10k graph)", category: "Cypher Advanced" },
    query_merge_upsert: { name: "MERGE Upsert ON CREATE/MATCH (10k graph)", category: "Cypher Advanced" },
    wal_single_fsync_on: { name: "WAL Single Write (fsync=on)", category: "WAL Durability" },
    wal_single_fsync_off: { name: "WAL Single Write (fsync=off)", category: "WAL Durability" },
    wal_batch_10k_fsync_on: { name: "WAL Batch 10k Nodes (fsync=on)", category: "WAL Durability" },
    wal_batch_10k_fsync_off: { name: "WAL Batch 10k Nodes (fsync=off)", category: "WAL Durability" },
  };
  const CATEGORY_ORDER = [
    "Writes",
    "Updates & Deletes",
    "Traversal & Query",
    "Cypher Advanced",
    "WAL Durability",
  ];

  // =========================================================================
  // Force-Directed HiDPI HTML5 Canvas Graph Renderer
  // =========================================================================
  class GraphViewport {
    constructor(canvas, onSelect) {
      this.canvas = canvas;
      this.ctx = canvas.getContext("2d");
      this.onSelect = onSelect;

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

      this.dragMode = null; // 'node' | 'pan' | null
      this.dragNode = null;
      this.dragMoved = false;
      this.lastClientX = 0;
      this.lastClientY = 0;

      this.nodeRadius = 22;

      this._bindEvents();
      this.resize();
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
      const ringRadius = Math.max(110, Math.sqrt(Math.max(count, 1)) * 58);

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

      this.selected = null;
      this.hovered = null;
      if (this.onSelect) this.onSelect(null);

      // Warm-run a few physics steps synchronously so initial layout looks immediately balanced.
      this.reheat(1.0);
      if (this.nodes.length > 0 && prevPositions.size === 0) {
        for (let i = 0; i < 45; i += 1) {
          this._stepPhysics();
        }
      }
      this.fitView();
      this._ensureLoop();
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

      const repulsion = 15500;
      const springLength = 140;
      const springK = 0.042;
      const centerK = 0.012;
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
        const loopR = edge.curveOffset || 42;
        return {
          isLoop: true,
          src,
          dst,
          cx: src.x,
          cy: src.y - this.nodeRadius - loopR * 0.72,
          loopR,
          labelX: src.x,
          labelY: src.y - this.nodeRadius - loopR * 1.48,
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
        const dx = worldX - n.x;
        const dy = worldY - n.y;
        if (dx * dx + dy * dy <= (this.nodeRadius + 4) * (this.nodeRadius + 4)) {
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
      const labelBg = isDark ? "rgba(13, 17, 26, 0.88)" : "rgba(255, 255, 255, 0.92)";
      const labelBorder = isDark ? "rgba(148, 163, 184, 0.25)" : "rgba(15, 23, 42, 0.16)";
      const labelText = isDark ? "#cbd5e1" : "#334155";
      const nodeLabelColor = isDark ? "#e2e8f0" : "#0f172a";

      // 1. Draw Edges
      for (let i = 0; i < this.edges.length; i += 1) {
        const edge = this.edges[i];
        const geom = this._edgeGeometry(edge);
        if (!geom) continue;

        const isSelected = this.selected && this.selected.kind === "edge" && this.selected.data.id === edge.id;
        const isHovered = this.hovered && this.hovered.kind === "edge" && this.hovered.data.id === edge.id;
        const active = isSelected || isHovered;

        ctx.save();
        ctx.strokeStyle = active ? edgeHighlight : edgeStroke;
        ctx.fillStyle = active ? edgeHighlight : edgeStroke;
        ctx.lineWidth = active ? 2.4 : 1.5;

        if (geom.isLoop) {
          const r = geom.loopR * 0.72;
          ctx.beginPath();
          ctx.arc(geom.cx, geom.cy, r, 0.35 * Math.PI, 2.15 * Math.PI);
          ctx.stroke();

          // Arrowhead on self-loop
          const endAngle = 2.15 * Math.PI;
          const ax = geom.cx + Math.cos(endAngle) * r;
          const ay = geom.cy + Math.sin(endAngle) * r;
          this._drawArrowhead(ctx, ax, ay, endAngle + Math.PI / 2, 7.5);
        } else {
          // Stop line cleanly at destination node circle border
          const endDx = geom.dst.x - geom.ctrlX;
          const endDy = geom.dst.y - geom.ctrlY;
          const endLen = Math.hypot(endDx, endDy) || 1;
          const targetX = geom.dst.x - (endDx / endLen) * (this.nodeRadius + 4);
          const targetY = geom.dst.y - (endDy / endLen) * (this.nodeRadius + 4);

          ctx.beginPath();
          ctx.moveTo(geom.src.x, geom.src.y);
          ctx.quadraticCurveTo(geom.ctrlX, geom.ctrlY, targetX, targetY);
          ctx.stroke();

          const angle = Math.atan2(endDy, endDx);
          this._drawArrowhead(ctx, targetX, targetY, angle, 8);
        }

        // Relationship type pill at edge midpoint (only when zoom is readable)
        if (this.scale >= 0.45) {
          ctx.font = "600 9.5px ui-monospace, SFMono-Regular, Menlo, monospace";
          const text = edge.rel_type;
          const tw = ctx.measureText(text).width;
          const pw = tw + 10;
          const ph = 15;
          const rx = geom.labelX - pw / 2;
          const ry = geom.labelY - ph / 2;

          ctx.fillStyle = active ? "#6366f1" : labelBg;
          ctx.strokeStyle = active ? "#818cf8" : labelBorder;
          ctx.lineWidth = 1;
          this._roundRect(ctx, rx, ry, pw, ph, 4);
          ctx.fill();
          ctx.stroke();

          ctx.fillStyle = active ? "#ffffff" : labelText;
          ctx.textAlign = "center";
          ctx.textBaseline = "middle";
          ctx.fillText(text, geom.labelX, geom.labelY + 0.5);
        }
        ctx.restore();
      }

      // 2. Draw Nodes
      for (let i = 0; i < this.nodes.length; i += 1) {
        const node = this.nodes[i];
        const isSelected = this.selected && this.selected.kind === "node" && this.selected.data.id === node.id;
        const isHovered = this.hovered && this.hovered.kind === "node" && this.hovered.data.id === node.id;

        ctx.save();

        // Selection / hover halo
        if (isSelected || isHovered) {
          ctx.beginPath();
          ctx.arc(node.x, node.y, this.nodeRadius + 7, 0, Math.PI * 2);
          ctx.fillStyle = isSelected ? "rgba(99, 102, 241, 0.28)" : "rgba(148, 163, 184, 0.18)";
          ctx.fill();
        }

        // Main node circle
        ctx.beginPath();
        ctx.arc(node.x, node.y, this.nodeRadius, 0, Math.PI * 2);
        ctx.fillStyle = node.color;
        ctx.fill();

        // Crisp border ring
        ctx.lineWidth = isSelected ? 3 : 2;
        ctx.strokeStyle = isSelected ? "#ffffff" : (isDark ? "rgba(255,255,255,0.28)" : "rgba(15,23,42,0.18)");
        ctx.stroke();

        // Inner badge text (primary label initial / short tag)
        const primaryLabel = (node.labels && node.labels[0]) ? node.labels[0] : "N";
        const monogram = primaryLabel.slice(0, 1).toUpperCase();
        ctx.fillStyle = "#ffffff";
        ctx.font = "700 12px -apple-system, BlinkMacSystemFont, sans-serif";
        ctx.textAlign = "center";
        ctx.textBaseline = "middle";
        ctx.fillText(monogram, node.x, node.y + 0.5);

        // Node caption below circle
        if (this.scale >= 0.35) {
          const title = node.displayTitle.length > 22
            ? `${node.displayTitle.slice(0, 20)}…`
            : node.displayTitle;
          ctx.font = "600 11px -apple-system, BlinkMacSystemFont, sans-serif";
          const tw = ctx.measureText(title).width;
          const py = node.y + this.nodeRadius + 13;

          ctx.fillStyle = isDark ? "rgba(9, 12, 18, 0.74)" : "rgba(248, 250, 252, 0.86)";
          this._roundRect(ctx, node.x - tw / 2 - 5, py - 8, tw + 10, 16, 4);
          ctx.fill();

          ctx.fillStyle = nodeLabelColor;
          ctx.textAlign = "center";
          ctx.textBaseline = "middle";
          ctx.fillText(title, node.x, py);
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
    lastQueryResp: null,
    lastRawJson: {},
    lastPlan: "",
    activeTab: "graph",
    tableSort: { col: -1, asc: true },
    benchmarks: null,
    benchMetric: "throughput", // "throughput" | "latency"
    clearArmedTimer: null,
    queryInFlight: false,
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
    btnSeed: document.getElementById("btn-seed"),
    btnEmptySeed: document.getElementById("btn-empty-seed"),
    btnClear: document.getElementById("btn-clear"),
    btnClearLabel: document.getElementById("btn-clear-label"),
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
    idxLabel: document.getElementById("idx-label"),
    idxProp: document.getElementById("idx-prop"),
    sidebarPresets: document.getElementById("sidebar-presets"),

    historySelect: document.getElementById("history-select"),
    telemetryBadge: document.getElementById("telemetry-badge"),
    cypherInput: document.getElementById("cypher-input"),
    btnRun: document.getElementById("btn-run"),
    btnExplain: document.getElementById("btn-explain"),
    queryError: document.getElementById("query-error"),
    queryErrorText: document.getElementById("query-error-text"),

    badgeGraph: document.getElementById("badge-graph"),
    badgeTable: document.getElementById("badge-table"),
    graphCanvas: document.getElementById("graph-canvas"),
    graphLegend: document.getElementById("graph-legend"),
    graphEmpty: document.getElementById("graph-empty"),
    btnZoomIn: document.getElementById("btn-zoom-in"),
    btnZoomOut: document.getElementById("btn-zoom-out"),
    btnFit: document.getElementById("btn-fit"),
    btnPhysics: document.getElementById("btn-physics"),
    btnRelayout: document.getElementById("btn-relayout"),

    inspectorDrawer: document.getElementById("inspector-drawer"),
    inspectorKind: document.getElementById("inspector-kind"),
    inspectorId: document.getElementById("inspector-id"),
    inspectorBody: document.getElementById("inspector-body"),
    btnInspectorClose: document.getElementById("btn-inspector-close"),

    tableToolbar: document.getElementById("table-toolbar"),
    tableSummary: document.getElementById("table-summary"),
    tableContainer: document.getElementById("table-container"),

    explainCallout: document.getElementById("explain-callout"),
    explainTree: document.getElementById("explain-tree"),

    jsonMeta: document.getElementById("json-meta"),
    jsonPre: document.getElementById("json-pre"),
    btnCopyJson: document.getElementById("btn-copy-json"),

    benchContainer: document.getElementById("bench-container"),
    toastContainer: document.getElementById("toast-container"),
  };

  const viewport = new GraphViewport(el.graphCanvas, renderInspector);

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
      el.storageBadgeText.textContent = `WAL · ${overview.sync_mode}`;
      el.storageBadge.title = `WAL file: ${overview.wal_path} (${overview.sync_mode})`;
      el.btnFlush.hidden = false;
    } else {
      el.storageBadgeText.textContent = "In-Memory";
      el.storageBadge.title = "Ephemeral in-memory graph store (pass --db <PATH> for WAL)";
      el.btnFlush.hidden = true;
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

    // Indexes
    renderIndexes(overview.indexes || []);

    if (updateGraphCanvas && overview.graph) {
      renderGraphPayload(overview.graph);
    }
  }

  function renderIndexes(indexes) {
    el.indexesCount.textContent = String(indexes.length);
    if (indexes.length === 0) {
      el.sidebarIndexes.innerHTML = `<span class="muted-hint">No secondary indexes</span>`;
      return;
    }
    el.sidebarIndexes.innerHTML = indexes.map((idx) => `
      <div class="index-badge">
        <span class="index-badge-text">(:${escapeHtml(idx.label)} {${escapeHtml(idx.property)}})</span>
        <button class="index-del-btn" data-drop-label="${escapeHtml(idx.label)}" data-drop-prop="${escapeHtml(idx.property)}" title="Drop index" type="button">&times;</button>
      </div>
    `).join("");
  }

  function renderPresets() {
    el.sidebarPresets.innerHTML = CYPHER_PRESETS.map((p, i) => `
      <button class="preset-btn" data-preset="${i}" type="button">
        <div class="preset-top">
          <span class="preset-title">${escapeHtml(p.title)}</span>
          <span class="preset-tag">${escapeHtml(p.tag)}</span>
        </div>
        <span class="preset-desc">${escapeHtml(p.desc)}</span>
      </button>
    `).join("");
  }

  // --- Graph Payload + Legend ---
  function renderGraphPayload(graphPayload) {
    const nodes = (graphPayload && graphPayload.nodes) ? graphPayload.nodes : [];
    const edges = (graphPayload && graphPayload.edges) ? graphPayload.edges : [];
    el.badgeGraph.textContent = `${nodes.length}N · ${edges.length}E`;
    el.graphEmpty.hidden = nodes.length > 0;

    // Build legend of active labels in current graph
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

    viewport.setGraph({ nodes, edges });
  }

  // --- Inline Inspector Drawer ---
  function renderInspector(selection) {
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
      const labels = data.labels && data.labels.length > 0 ? data.labels : ["Unlabeled"];
      html += `<div>
        <div class="inspector-section-title">Labels</div>
        <div class="inspector-pills">
          ${labels.map((l) => `<span class="label-pill" style="background:${colorForLabel(l)}">:${escapeHtml(l)}</span>`).join("")}
        </div>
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
        ${entries.map(([k, v]) => `<tr><th>${escapeHtml(k)}</th><td>${formatScalarHtml(v)}</td></tr>`).join("")}
      </tbody></table>`;
    }
    html += `</div>`;

    if (isNode) {
      html += `<div class="inspector-actions">
        <button class="btn btn-primary-soft btn-xs" id="btn-inspect-expand" data-node-id="${data.id}" type="button">Expand Neighbors</button>
      </div>`;
    }

    el.inspectorBody.innerHTML = html;

    const expandBtn = document.getElementById("btn-inspect-expand");
    if (expandBtn) {
      expandBtn.addEventListener("click", () => {
        const nid = expandBtn.getAttribute("data-node-id");
        runCypher(`MATCH (n)-[r]-(m) WHERE id(n) = ${nid} RETURN n, r, m LIMIT 50`);
      });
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

  // --- EXPLAIN Plan Highlighting ---
  function classifyPlanOp(opName) {
    if (opName === "PropertyIndexSeek") return "op-index";
    if (opName === "LabelScan" || opName === "AllNodesScan" || opName === "SingleRow") return "op-scan";
    if (opName.includes("Expand") || opName.includes("ShortestPath") || opName === "OptionalMatch") return "op-expand";
    if (opName.includes("Limit") || opName === "SkipLimit") return "op-limit";
    if (opName === "Filter") return "op-filter";
    return "op-other";
  }

  function renderExplainView(planText) {
    state.lastPlan = planText || "";
    if (!planText) {
      el.explainCallout.hidden = true;
      el.explainTree.innerHTML = `<div class="panel-placeholder">Click <strong>Explain</strong> or run a query to inspect its physical execution plan.</div>`;
      return;
    }

    const usesIndex = planText.includes("PropertyIndexSeek");
    const usesLabelScan = planText.includes("LabelScan");
    el.explainCallout.hidden = false;
    if (usesIndex) {
      el.explainCallout.className = "explain-callout indexed";
      el.explainCallout.innerHTML = `<strong>Index Accelerated:</strong> Planner selected <code>PropertyIndexSeek</code> for O(1) secondary property lookup.`;
    } else if (usesLabelScan) {
      el.explainCallout.className = "explain-callout";
      el.explainCallout.innerHTML = `<strong>Tip:</strong> Plan uses <code>LabelScan</code>. Create a secondary index in the left sidebar (e.g. <code>Person</code> + <code>name</code>) and click <strong>Explain</strong> again to see <code>PropertyIndexSeek</code>.`;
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
      const rest = match[3] || "";
      const guide = depth > 0 ? `${"│  ".repeat(depth - 1)}├─ ` : "";
      const cls = classifyPlanOp(op);
      return `<div class="plan-line"><span class="plan-guide">${guide}</span><span class="plan-op ${cls}">${escapeHtml(op)}</span><span class="plan-rest">${escapeHtml(rest)}</span></div>`;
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
        } else if (category === "WAL Durability") {
          html += `<div class="bar-line">
            <span class="bar-label">Neo4j 5 CE (HTTP)</span>
            <span style="color:var(--text-muted);font-size:11.5px;font-style:italic;">N/A (embedded WAL durability scenario)</span>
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

  async function runCypher(overrideCypher) {
    if (state.queryInFlight) return;
    if (overrideCypher !== undefined) {
      el.cypherInput.value = overrideCypher;
      autoResizeEditor();
    }
    const cypher = el.cypherInput.value.trim();
    if (!cypher) {
      showError("Please enter a Cypher query.");
      return;
    }

    clearError();
    state.queryInFlight = true;
    el.btnRun.disabled = true;
    el.btnExplain.disabled = true;
    try {
      const res = await apiRequest("POST", "/api/query", { cypher });
      renderJsonView(res.data, `POST /api/query · HTTP ${res.status}`);

      if (!res.ok || !res.data.ok) {
        showError(res.data.error || "Query failed");
        return;
      }

      pushHistory(cypher);
      state.lastQueryResp = res.data;
      state.tableSort = { col: -1, asc: true };

      el.telemetryBadge.className = "telemetry-badge ok";
      el.telemetryBadge.textContent = formatTelemetry(res.data);

      renderTableView(res.data);
      renderExplainView(res.data.plan || "");

      const s = res.data.stats || {};
      const mutated = Boolean(
        s.nodes_created || s.edges_created || s.nodes_deleted || s.edges_deleted || s.labels_added || s.properties_set
      );
      const indexChanged = /\b(CREATE|DROP)\s+INDEX\b/i.test(cypher);
      const hasGraph = Boolean(res.data.graph && (res.data.graph.nodes || []).length > 0);

      if (hasGraph) {
        renderGraphPayload(res.data.graph);
        if (state.activeTab === "explain" || state.activeTab === "benchmarks") {
          switchTab("graph");
        }
      } else {
        // Clear stale graph badge & canvas when a scalar/aggregate query returns 0 entities
        if (!mutated) {
          renderGraphPayload({ nodes: [], edges: [] });
        }
        if (state.activeTab === "graph" && (res.data.columns || []).length > 0) {
          switchTab("table");
        }
      }

      // Only fetch /api/overview when the query actually mutated graph data or indexes
      if (mutated || indexChanged) {
        await refreshOverview(mutated && !hasGraph);
      }
    } catch (err) {
      showError(`Network error: ${err.message}`);
    } finally {
      state.queryInFlight = false;
      el.btnRun.disabled = false;
      el.btnExplain.disabled = false;
    }
  }

  async function runExplain(overrideCypher) {
    if (state.queryInFlight) return;
    if (overrideCypher !== undefined) {
      el.cypherInput.value = overrideCypher;
      autoResizeEditor();
    }
    const cypher = el.cypherInput.value.trim();
    if (!cypher) {
      showError("Please enter a Cypher query to explain.");
      return;
    }

    clearError();
    state.queryInFlight = true;
    el.btnRun.disabled = true;
    el.btnExplain.disabled = true;
    try {
      const res = await apiRequest("POST", "/api/explain", { cypher });
      renderJsonView(res.data, `POST /api/explain · HTTP ${res.status}`);
      if (!res.ok || !res.data.ok) {
        showError(res.data.error || "Explain failed");
        return;
      }
      el.telemetryBadge.className = "telemetry-badge ok";
      el.telemetryBadge.textContent = "EXPLAIN plan ready";
      renderExplainView(res.data.plan);
      switchTab("explain");
    } catch (err) {
      showError(`Network error: ${err.message}`);
    } finally {
      state.queryInFlight = false;
      el.btnRun.disabled = false;
      el.btnExplain.disabled = false;
    }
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
      if (res.ok) toast("WAL flushed to disk");
      else toast(res.data.error || "Flush failed", "err");
    });

    // Editor controls
    el.btnRun.addEventListener("click", () => runCypher());
    el.btnExplain.addEventListener("click", () => runExplain());
    el.cypherInput.addEventListener("input", autoResizeEditor);
    el.cypherInput.addEventListener("keydown", (evt) => {
      if ((evt.metaKey || evt.ctrlKey) && evt.key === "Enter") {
        evt.preventDefault();
        if (evt.shiftKey) runExplain();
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
      const label = btn.getAttribute("data-drop-label");
      const property = btn.getAttribute("data-drop-prop");
      const res = await apiRequest("DELETE", "/api/indexes", { label, property });
      if (res.ok) {
        renderIndexes(res.data.indexes || []);
        toast(`Dropped index (:${label} {${property}})`);
      } else {
        toast(res.data.error || "Failed to drop index", "err");
      }
    });

    el.formCreateIndex.addEventListener("submit", async (evt) => {
      evt.preventDefault();
      const label = el.idxLabel.value.trim();
      const property = el.idxProp.value.trim();
      if (!label || !property) return;
      const res = await apiRequest("POST", "/api/indexes", { label, property });
      if (res.ok) {
        el.idxLabel.value = "";
        el.idxProp.value = "";
        renderIndexes(res.data.indexes || []);
        toast(`Created index (:${label} {${property}})`);
      } else {
        toast(res.data.error || "Failed to create index", "err");
      }
    });

    el.sidebarPresets.addEventListener("click", (evt) => {
      const btn = evt.target.closest("[data-preset]");
      if (!btn) return;
      const preset = CYPHER_PRESETS[Number(btn.getAttribute("data-preset"))];
      if (!preset) return;
      if (preset.mode === "explain") {
        runExplain(preset.cypher);
      } else {
        runCypher(preset.cypher);
      }
    });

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
    el.btnInspectorClose.addEventListener("click", () => {
      viewport.selected = null;
      renderInspector(null);
      viewport.render();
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
