"""Offline integrity checks for repository status documentation using CommonMark AST parsing."""

import json
from pathlib import Path
import re
import unittest
from urllib.parse import unquote, urlsplit

from markdown_it import MarkdownIt


ROOT = Path(__file__).resolve().parents[2]
PARSER = MarkdownIt("commonmark")


def walk_tokens(tokens):
    for token in tokens:
        yield token
        if token.children:
            yield from walk_tokens(token.children)


def walk_non_image_tokens(tokens):
    for token in tokens:
        if token.type == "image":
            continue
        yield token
        if token.children:
            yield from walk_non_image_tokens(token.children)


def rendered_link_destinations(text):
    """Yield every rendered CommonMark navigable link (`href`) destination (excluding images and image alt text)."""
    for token in walk_non_image_tokens(PARSER.parse(text)):
        if token.type == "link_open":
            href = token.attrGet("href")
            if href:
                yield href


def rendered_markdown_destinations(text):
    """Yield every rendered CommonMark link (`href`) and image (`src`) destination."""
    for token in walk_tokens(PARSER.parse(text)):
        if token.type == "link_open":
            href = token.attrGet("href")
            if href:
                yield href
        elif token.type == "image":
            src = token.attrGet("src")
            if src:
                yield src


def all_markdown_destinations(text):
    """Yield rendered destinations plus all CommonMark link reference definition `href`s."""
    env = {}
    tokens = PARSER.parse(text, env)
    for token in walk_tokens(tokens):
        if token.type == "link_open":
            href = token.attrGet("href")
            if href:
                yield href
        elif token.type == "image":
            src = token.attrGet("src")
            if src:
                yield src
    for ref in env.get("references", {}).values():
        href = ref.get("href")
        if href:
            yield href


def local_target(document, target):
    parts = urlsplit(target)
    if parts.scheme or parts.netloc or not parts.path or parts.path.startswith("/"):
        return None
    return (document.parent / unquote(parts.path)).resolve()


def unresolved_local_targets(document, text):
    """Return all relative link targets in `text` that do not resolve to a repository file."""
    missing = []
    for target in dict.fromkeys(all_markdown_destinations(text)):
        resolved = local_target(document, target)
        if resolved is not None and not (
            resolved.is_relative_to(ROOT) and resolved.is_file()
        ):
            missing.append(target)
    return missing


class StatusDocumentationTests(unittest.TestCase):
    def test_v010_preview_release_links_and_positioning(self):
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        changelog = (ROOT / "CHANGELOG.md").read_text(encoding="utf-8")
        release_notes = (ROOT / "docs/releases/v0.1.0-draft-release-notes.md").read_text(
            encoding="utf-8"
        )
        self.assertIn("Public Developer Preview", readme)
        self.assertIn("docs/releases/v0.1.0-draft-release-notes.md", readme)
        self.assertIn("docs/evidence/v0.1.0-public-export-audit.md", readme)
        self.assertIn("docs/evidence/v0.1.0-cleanroom-quickstart-report.md", readme)
        for feature in (
            "bounded LRU",
            "durable human approval",
            "RuntimeBackendAdapter",
            "live small-node",
        ):
            self.assertIn(feature.lower(), changelog.lower())
        for required in (
            "not production-ready",
            "not arbitrary hostile multi-tenant safe",
            "no exactly-once external effects",
            "docs/assets/wasmagenthq-banner.svg".replace("docs/", "../"),
            "../sizing-guide.md",
        ):
            normalized = " ".join(release_notes.lower().split())
            self.assertIn(required.lower(), normalized)
        self.assertNotIn("callagent", release_notes.lower())

    def test_local_markdown_links_resolve_to_repository_files(self):
        documents = [ROOT / "README.md", *sorted((ROOT / "docs").rglob("*.md"))]
        for document in documents:
            missing = unresolved_local_targets(
                document, document.read_text(encoding="utf-8")
            )
            self.assertEqual(
                missing,
                [],
                f"{document.relative_to(ROOT)}: unresolved relative targets {missing}",
            )

    def test_readme_has_current_status_links(self):
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        self.assertNotIn(
            "currently in the **architecture and minimum viable POC stage**", readme
        )
        rendered_targets = set(rendered_markdown_destinations(readme))
        self.assertIn("docs/project-status-and-roadmap.md", rendered_targets)
        self.assertIn("docs/development-coordination.md", rendered_targets)

    def test_phase2_sizing_receipts_and_guide_contract(self):
        guide = (ROOT / "docs/sizing-guide.md").read_text(encoding="utf-8")
        benchmarks = (ROOT / "docs/benchmarks.md").read_text(encoding="utf-8")
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        guide_links = set(rendered_link_destinations(guide))
        benchmark_links = set(rendered_link_destinations(benchmarks))
        readme_links = set(rendered_link_destinations(readme))

        receipt_names = {
            "small-2g": "k8s-small-node-v2-small-2g.json",
            "small-4g": "k8s-small-node-v2-small-4g.json",
            "medium-8g": "k8s-small-node-v2-medium-8g.json",
        }
        for budget, name in receipt_names.items():
            receipt_path = ROOT / "docs/evidence" / name
            self.assertTrue(
                receipt_path.is_file(),
                f"missing receipt {receipt_path.relative_to(ROOT)}",
            )
            self.assertIn(f"evidence/{name}", guide_links)
            self.assertIn(f"evidence/{name}", benchmark_links)
            self.assertIn(f"docs/evidence/{name}", readme_links)
            self.assertIn(
                "gh workflow run k8s-small-node-validation.yml "
                "--repo lukeorellana/WasmAgentHQ --ref main "
                f"-f mode=live -f budget={budget} -f duration_seconds=900",
                guide,
            )
            receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
            self.assertEqual(receipt["schema_version"], "k8s-small-node-v2")
            self.assertEqual(receipt["budget"], budget)
            self.assertEqual(receipt["oom_kill_events"], 0)
            for concurrency in ("c10", "c50", "c100"):
                result = receipt["sustained_worker_http_load"][concurrency]
                self.assertGreater(result["completed_ok"], 0)
                self.assertEqual(result["errors"], 0)
                self.assertEqual(result["error_rate"], 0.0)
                self.assertIn("p50_ms", result)
                self.assertIn("p95_ms", result)
                self.assertIn("p99_ms", result)
            durable = receipt["durable_kill_recovery"]
            self.assertTrue(durable["recovered"])
            self.assertTrue(durable["registration_reconciled"])
            self.assertTrue(durable["checkpoint_preserved"])
            self.assertTrue(durable["zero_duplicate_committed_effects"])
            self.assertEqual(durable["stale_duplicate_commit_http_status"], 409)
            peak_app = (
                receipt["continuous_telemetry"]["peak_app_stack_cgroup_bytes"]
                / 1048576
            )
            self.assertGreaterEqual(peak_app, 90)
            self.assertLessEqual(peak_app, 105)

        for run_id in ("47713419589", "47713421829", "47713424044"):
            self.assertIn(
                f"https://github.com/lukeorellana/WasmAgentHQ/actions/runs/{run_id}",
                guide_links,
            )
        for text in (
            "2665.580 ms",
            "21600.44 ms",
            "991.74 ms",
            "2721.41 ms",
            "409",
            "zero OOMKills",
            "4 GiB-8 GiB RAM",
            "`wasm-worker: 512 MiB`",
            "`control-plane: 256 MiB`",
            "`postgresql: 1024 MiB`",
            "gh workflow run k8s-small-node-validation.yml",
            "No cloud cost savings are claimed",
        ):
            self.assertIn(text, guide)
        self.assertIn("docs/sizing-guide.md", readme_links)
        self.assertIn("sizing-guide.md", benchmark_links)

    def _sizing_measurement_tables(self, guide):
        tables = {}
        rows = None
        for token in MarkdownIt("commonmark").enable("table").parse(guide):
            if token.type == "table_open":
                rows = []
            elif token.type == "tr_open":
                rows.append([])
            elif token.type == "inline" and rows is not None:
                text, _ = self._inline_text_and_links(token.children or [])
                rows[-1].append(text)
            elif token.type == "table_close":
                tables[tuple(rows[0])] = rows[1:]
                rows = None
        return tables

    def test_sizing_measurement_tables_match_raw_receipts(self):
        guide = (ROOT / "docs/sizing-guide.md").read_text(encoding="utf-8")
        tables = self._sizing_measurement_tables(guide)
        http_rows = next(rows for header, rows in tables.items() if "RPS" in header)
        durable_rows = next(
            rows for header, rows in tables.items() if "Mid-flight kill total" in header
        )
        app_rows = next(
            rows for header, rows in tables.items() if "Worker RSS idle" in header
        )
        node_header, node_rows = next(
            (header, rows)
            for header, rows in tables.items()
            if "Peak full-node cgroup" in header
        )
        self.assertEqual(len(http_rows), 9)
        self.assertEqual(len(durable_rows), 3)
        self.assertEqual(len(app_rows), 3)
        self.assertEqual(len(node_rows), 3)

        for index, budget in enumerate(("small-2g", "small-4g", "medium-8g")):
            receipt = json.loads(
                (ROOT / f"docs/evidence/k8s-small-node-v2-{budget}.json").read_text(
                    encoding="utf-8"
                )
            )
            with self.subTest(budget=budget):
                for phase_index, concurrency in enumerate(("c10", "c50", "c100")):
                    result = receipt["sustained_worker_http_load"][concurrency]
                    self.assertEqual(
                        http_rows[index * 3 + phase_index],
                        [
                            budget,
                            concurrency,
                            f"{result['duration_seconds']:.2f} s",
                            f"{result['completed_ok']:,}",
                            f"{result['throughput_rps']:.2f}",
                            *(
                                f"{result[key]:.3f} ms"
                                for key in ("p50_ms", "p95_ms", "p99_ms")
                            ),
                            f"{result['errors']} ({result['error_rate'] * 100:.1f}%)",
                            str(receipt["oom_kill_events"]),
                        ],
                    )
                durable = receipt["durable_kill_recovery"]
                row = durable_rows[index]
                self.assertEqual(row[0], budget)
                self.assertEqual(
                    float(row[2].split(" ms", 1)[0].replace(",", "")),
                    durable["total_durable_recovery_ms"],
                )
                self.assertEqual(row[3], f"{durable['rollout_ms']:.2f} ms")
                self.assertEqual(
                    row[1:2] + row[4:7],
                    ["Yes", "Yes", "Yes", str(durable["resume_http_status"])],
                )
                self.assertEqual(row[7], str(durable["complete_http_status"]))
                self.assertEqual(row[8], "409, zero duplicate effects")

                telemetry = receipt["continuous_telemetry"]
                self.assertEqual(
                    app_rows[index],
                    [
                        budget,
                        *(
                            f"{telemetry[f'{phase}_worker_rss_bytes'] / 2**20:.3f} MiB"
                            for phase in ("idle", "peak", "steady")
                        ),
                        *(
                            f"{receipt['pods'][component]['cgroup_memory_current_bytes'] / 2**20:.3f} MiB"
                            for component in ("wasm-worker", "control-plane", "postgresql")
                        ),
                        " / ".join(
                            f"{telemetry[f'{phase}_app_stack_cgroup_bytes'] / 2**20:.3f}"
                            for phase in ("idle", "peak", "steady")
                        ) + " MiB",
                    ],
                )
                row = node_rows[index]
                self.assertEqual(row[0], budget)
                reported_gib = float(re.search(r"([\d.]+) GiB", row[1]).group(1))
                self.assertAlmostEqual(
                    reported_gib,
                    telemetry["peak_node_cgroup_bytes"] / 2**30,
                    delta=0.001,
                )
                self.assertIn(f"({telemetry['peak_node_cgroup_bytes']} B)", row[1])
                self.assertEqual(
                    row[2],
                    f"~{telemetry['cluster_and_cilium_overhead_bytes'] / 2**20:.3f} MiB",
                )
                self.assertEqual(
                    row[3],
                    f"{telemetry['idle_node_cgroup_bytes'] / 2**20:.3f} MiB "
                    f"({telemetry['idle_node_cgroup_bytes'] / 2**30:.3f} GiB)",
                )
        self.assertEqual(node_header[2], "Steady overhead beyond application stack")

    def _assert_contract_decision_consistency(self, readme_text, roadmap_text):
        self.assertIn(
            "**Agent contract:** Spin HTTP/JSON, with shared wire definitions in\n"
            "`crates/protocol`, is the supported POC and current interface. Custom WIT\n"
            "worlds are deferred; see [ADR 0004](docs/adr/0004-http-json-agent-contract.md).",
            readme_text,
        )
        self.assertIn(
            "- Component Model execution with the supported Spin HTTP/JSON contract; custom\n"
            "  WIT worlds are a deferred future option ([ADR 0004](docs/adr/0004-http-json-agent-contract.md))",
            readme_text,
        )
        self.assertNotIn("\n- WIT / Component Model agent contracts\n", readme_text)
        self.assertNotRegex(
            readme_text,
            r"(?i)(?:http/json\s+is\s+(?:not\s+supported|unsupported)|custom\s+wit[^\n.]{0,40}\bis\s+(?:the\s+)?current)",
        )
        delivered_section, remaining_section = roadmap_text.split("## Remaining gated decisions and acceptance", 1)
        self.assertIn(
            "| Agent contract decision (`wasm-i4c.3.7`) | Decided via [ADR 0004](adr/0004-http-json-agent-contract.md) "
            "([#26](https://github.com/lukeorellana/WasmAgentHQ/pull/26)): "
            "Spin HTTP/JSON (`crates/protocol`) is the supported agent contract and custom WIT worlds are deferred. |",
            delivered_section,
        )
        self.assertNotIn("wasm-i4c.3.7", remaining_section)
        self.assertNotRegex(
            remaining_section,
            r"(?i)decide[^\n]{0,60}\bwit\b|\bundecided\b",
        )

    def _inline_text_and_links(self, inline_children):
        """Extract visible inline text and exact (label, href) pairs from CommonMark inline tokens."""
        if any(child.type == "html_inline" for child in walk_tokens(inline_children)):
            raise AssertionError("unexpected inline HTML in status roadmap")
        text_parts = []
        links = []
        link_stack = []
        for child in walk_non_image_tokens(inline_children):
            if child.type == "link_open":
                link_stack.append([str(child.attrGet("href") or ""), []])
            elif child.type == "link_close":
                if link_stack:
                    href, label_parts = link_stack.pop()
                    label = re.sub(r"\s+", " ", "".join(label_parts)).strip()
                    links.append((label, href))
            elif child.type in ("text", "code_inline"):
                text_parts.append(child.content)
                for entry in link_stack:
                    entry[1].append(child.content)
            elif child.type in ("softbreak", "hardbreak"):
                text_parts.append(" ")
                for entry in link_stack:
                    entry[1].append(" ")
        return re.sub(r"\s+", " ", "".join(text_parts)).strip(), links

    def _parse_roadmap_sections(self, full_markdown):
        """Parse the full Markdown document once and group rendered prose, links, and table rows by H2 heading."""
        table_parser = MarkdownIt("commonmark").enable("table")
        tokens = table_parser.parse(full_markdown)
        sections = {"__intro__": {"prose": [], "paragraphs": [], "links": [], "rows": []}}
        current_h2 = "__intro__"
        i = 0
        in_table = False
        in_tbody = False
        current_row = None
        in_td = False
        while i < len(tokens):
            tok = tokens[i]
            if tok.type == "html_block":
                raise AssertionError("unexpected raw HTML block in status roadmap")
            if tok.type in ("fence", "code_block"):
                raise AssertionError("unexpected code block in status roadmap")
            if tok.type == "heading_open" and tok.tag == "h2":
                heading_inline = tokens[i + 1]
                h2_text, _ = self._inline_text_and_links(heading_inline.children or [])
                current_h2 = h2_text
                sections.setdefault(current_h2, {"prose": [], "paragraphs": [], "links": [], "rows": []})
                i += 3
                continue
            if tok.type == "table_open":
                in_table = True
            elif tok.type == "table_close":
                in_table = False
            elif tok.type == "tbody_open":
                in_tbody = True
            elif tok.type == "tbody_close":
                in_tbody = False
            elif in_tbody and tok.type == "tr_open":
                current_row = []
            elif in_tbody and tok.type == "tr_close" and current_row is not None:
                sections[current_h2]["rows"].append(current_row)
                current_row = None
            elif in_tbody and tok.type == "td_open":
                in_td = True
            elif in_tbody and tok.type == "td_close":
                in_td = False
            elif in_tbody and in_td and tok.type == "inline" and current_row is not None:
                cell_text, cell_links = self._inline_text_and_links(tok.children or [])
                current_row.append((cell_text, cell_links))
                sections[current_h2]["prose"].append(cell_text)
                sections[current_h2]["links"].extend(cell_links)
            elif not in_table and tok.type == "inline":
                if not (i > 0 and tokens[i - 1].type == "heading_open" and tokens[i - 1].tag == "h1"):
                    para_text, para_links = self._inline_text_and_links(tok.children or [])
                    sections[current_h2]["prose"].append(para_text)
                    sections[current_h2]["paragraphs"].append(para_text)
                    sections[current_h2]["links"].extend(para_links)
            i += 1
        return sections

    def _assert_historical_disposition_and_parked_mission_planner(self, roadmap_text):
        self.assertNotIn("<!--", roadmap_text)
        hrefs = {str(href) for href in rendered_link_destinations(roadmap_text)}
        self.assertFalse(
            any("github.com/lukeorellana/CallAgent/" in href for href in hrefs),
            f"mixed-case CallAgent URLs remain: {sorted(hrefs)}",
        )

        sections = self._parse_roadmap_sections(roadmap_text)
        intro = sections["__intro__"]
        intro_text = " ".join(intro["prose"])
        self.assertEqual(
            intro_text,
            "This is a source and evidence index for main through #26, not a task board or an activation record. "
            "Merged code and local/CI proofs do not establish live deployment, conformance, or an end-to-end production demo.",
        )
        self.assertEqual(
            intro["links"],
            [("#26", "https://github.com/lukeorellana/WasmAgentHQ/pull/26")],
        )

        self.assertIn("Historical and superseded artifacts", sections)
        hist = sections["Historical and superseded artifacts"]
        hist_rows = hist["rows"]
        self.assertEqual(len(hist_rows), 3, f"expected 3 rendered historical table rows, got {len(hist_rows)}")

        pr10_art, pr10_disp = hist_rows[0]
        self.assertEqual(pr10_art[0], "WasmAgentHQ PR #10 (wasm-i4c.5)")
        self.assertEqual(pr10_art[1], [("#10", "https://github.com/lukeorellana/WasmAgentHQ/pull/10")])
        self.assertEqual(
            pr10_disp[0],
            "Closed and superseded by Shared AKS one-node Option A and runtime retirement controls (#11, #16, #18); "
            "branch commits and PR history are preserved for reference, and no node or capacity increase is authorized.",
        )
        self.assertEqual(
            pr10_disp[1],
            [
                ("#11", "https://github.com/lukeorellana/WasmAgentHQ/pull/11"),
                ("#16", "https://github.com/lukeorellana/WasmAgentHQ/pull/16"),
                ("#18", "https://github.com/lukeorellana/WasmAgentHQ/pull/18"),
            ],
        )

        ca_art, ca_disp = hist_rows[1]
        self.assertEqual(ca_art[0], "CallAgent PRs #335 and #336 (wasm-i4c.5)")
        self.assertEqual(
            ca_art[1],
            [
                ("#335", "https://github.com/lukeorellana/callagent/pull/335"),
                ("#336", "https://github.com/lukeorellana/callagent/pull/336"),
            ],
        )
        self.assertEqual(
            ca_disp[0],
            "Closed and superseded by the merged WasmAgentHQ PostgreSQL + CallAgent protected Table Storage architecture "
            "(#17, #22; CallAgent #364, #367, #368, #372); branch commits and PR comments are preserved for reference.",
        )
        self.assertEqual(
            ca_disp[1],
            [
                ("#17", "https://github.com/lukeorellana/WasmAgentHQ/pull/17"),
                ("#22", "https://github.com/lukeorellana/WasmAgentHQ/pull/22"),
                ("CallAgent #364", "https://github.com/lukeorellana/callagent/pull/364"),
                ("#367", "https://github.com/lukeorellana/callagent/pull/367"),
                ("#368", "https://github.com/lukeorellana/callagent/pull/368"),
                ("#372", "https://github.com/lukeorellana/callagent/pull/372"),
            ],
        )

        iss_art, iss_disp = hist_rows[2]
        self.assertEqual(iss_art[0], "WasmAgentHQ issue #9 and CallAgent issue #337")
        self.assertEqual(
            iss_art[1],
            [
                ("#9", "https://github.com/lukeorellana/WasmAgentHQ/issues/9"),
                ("#337", "https://github.com/lukeorellana/callagent/issues/337"),
            ],
        )
        self.assertEqual(
            iss_disp[0],
            "Historical issues retained untouched as context references, not imported or modified, and not the current backlog.",
        )

        self.assertEqual(
            hist["paragraphs"],
            [
                "Superseded pull requests were closed with explicit user approval while keeping "
                "their commits and review comments intact. Historical GitHub issues remain "
                "untouched: no import or modification of historical issues into Beads, and no "
                "duplicate task board. The coordination policy governs the current backlog."
            ],
        )
        hist_visible = " | ".join(hist["prose"])
        self.assertNotRegex(
            hist_visible,
            r"(?i)(?:open\s+historical\s+proposal|no\s+unauthorized\s+closure|remains?\s+open|still\s+open|(?:artifacts|prs?|pull\s+requests?)\s+are\s+retained\s+untouched|issue\s+#?(?:9|337)\s+(?:was|were|is|are)\s+(?:imported|modified|closed))",
        )

        self.assertIn("Remaining gated decisions and acceptance", sections)
        rem = sections["Remaining gated decisions and acceptance"]
        rem_visible = " ".join(rem["prose"])
        self.assertNotIn("wasm-i4c.5", rem_visible)
        mp_matches = [row for row in rem["rows"] if row and row[0][0] == "wasm-i4c.2 (wasm-i4c.2.1)"]
        self.assertEqual(len(mp_matches), 1, f"expected 1 Mission Planner row, got {mp_matches}")
        mp_ref, mp_work = mp_matches[0]
        self.assertEqual(mp_ref[0], "wasm-i4c.2 (wasm-i4c.2.1)")
        self.assertEqual(
            mp_work[0],
            "Proposed Mission Planner / Attention Inbox phases P0–P5; explicitly parked until live call and form acceptance (wasm-i4c.1.7) completes, and not approved or delivered.",
        )

    def test_historical_pr_disposition_and_parked_mission_planner_are_consistent(self):
        roadmap = (ROOT / "docs/project-status-and-roadmap.md").read_text(encoding="utf-8")
        self._assert_historical_disposition_and_parked_mission_planner(roadmap)

        extra_gated_row = roadmap.replace(
            "| `wasm-i4c.3.2`, `wasm-i4c.3.3` | Additional runtime and authorization designs. |",
            "| `wasm-i4c.3.2`, `wasm-i4c.3.3` | Additional runtime and authorization designs. |\n"
            "| `wasm-i4c.3.4` | Separate future gateway conformance check. |",
            1,
        )
        self._assert_historical_disposition_and_parked_mission_planner(extra_gated_row)

        swapped_dispositions = roadmap.replace(
            "Closed and superseded by Shared AKS one-node Option A and runtime retirement controls ([#11](https://github.com/lukeorellana/WasmAgentHQ/pull/11), [#16](https://github.com/lukeorellana/WasmAgentHQ/pull/16), [#18](https://github.com/lukeorellana/WasmAgentHQ/pull/18)); branch commits and PR history are preserved for reference, and no node or capacity increase is authorized.",
            "__SWAP_PLACEHOLDER__",
            1,
        ).replace(
            "Closed and superseded by the merged WasmAgentHQ PostgreSQL + CallAgent protected Table Storage architecture ([#17](https://github.com/lukeorellana/WasmAgentHQ/pull/17), [#22](https://github.com/lukeorellana/WasmAgentHQ/pull/22); [CallAgent #364](https://github.com/lukeorellana/callagent/pull/364), [#367](https://github.com/lukeorellana/callagent/pull/367), [#368](https://github.com/lukeorellana/callagent/pull/368), [#372](https://github.com/lukeorellana/callagent/pull/372)); branch commits and PR comments are preserved for reference.",
            "Closed and superseded by Shared AKS one-node Option A and runtime retirement controls ([#11](https://github.com/lukeorellana/WasmAgentHQ/pull/11), [#16](https://github.com/lukeorellana/WasmAgentHQ/pull/16), [#18](https://github.com/lukeorellana/WasmAgentHQ/pull/18)); branch commits and PR history are preserved for reference, and no node or capacity increase is authorized.",
            1,
        ).replace(
            "__SWAP_PLACEHOLDER__",
            "Closed and superseded by the merged WasmAgentHQ PostgreSQL + CallAgent protected Table Storage architecture ([#17](https://github.com/lukeorellana/WasmAgentHQ/pull/17), [#22](https://github.com/lukeorellana/WasmAgentHQ/pull/22); [CallAgent #364](https://github.com/lukeorellana/callagent/pull/364), [#367](https://github.com/lukeorellana/callagent/pull/367), [#368](https://github.com/lukeorellana/callagent/pull/368), [#372](https://github.com/lukeorellana/callagent/pull/372)); branch commits and PR comments are preserved for reference.",
            1,
        )

        fenced_historical = roadmap.replace(
            "## Historical and superseded artifacts\n",
            "## Historical and superseded artifacts\n\n```markdown\n",
            1,
        ).replace(
            "## Remaining gated decisions and acceptance",
            "```\n\n## Remaining gated decisions and acceptance",
            1,
        )

        for mutated in (
            roadmap.replace(
                "through\n[#26](https://github.com/lukeorellana/WasmAgentHQ/pull/26)",
                "through\n[#25](https://github.com/lukeorellana/WasmAgentHQ/pull/25)",
                1,
            ),
            roadmap.replace(
                "through\n[#26](https://github.com/lukeorellana/WasmAgentHQ/pull/26)",
                "through #25 ([latest](https://github.com/lukeorellana/WasmAgentHQ/pull/26))\n\n```\nThis is a source and evidence index for `main` through\n[#26](https://github.com/lukeorellana/WasmAgentHQ/pull/26)\n```",
                1,
            ),
            roadmap.replace("| Artifact | Status and policy |\n| --- | --- |", "| Artifact | Status and policy |", 1),
            fenced_historical,
            roadmap.replace(
                "[#10](https://github.com/lukeorellana/WasmAgentHQ/pull/10)",
                "#10[](https://github.com/lukeorellana/WasmAgentHQ/pull/10)",
                1,
            ),
            roadmap.replace(
                "[#335](https://github.com/lukeorellana/callagent/pull/335)",
                "#335[](https://github.com/lukeorellana/callagent/pull/335)",
                1,
            ),
            swapped_dispositions,
            roadmap.replace("Closed and superseded by Shared AKS", "Open historical proposal, superseded by Shared AKS"),
            roadmap.replace(
                "no node or capacity increase is authorized.",
                "no node or capacity increase is authorized. PR #10 remains open.",
                1,
            ),
            roadmap.replace("https://github.com/lukeorellana/callagent/pull/335", "https://github.com/lukeorellana/CallAgent/pull/335"),
            roadmap.replace(
                "Historical GitHub issues remain\nuntouched:",
                "CallAgent issue [#337](https://github.com/lukeorellana/callagent/issues/337) was imported and modified. Historical GitHub issues remain\nuntouched:",
                1,
            ),
            roadmap.replace(
                "Superseded pull requests were closed with explicit user approval",
                "The PRs are retained untouched: no unauthorized closure",
                1,
            ),
            roadmap.replace("explicitly parked until live call and form acceptance", "approved for immediate implementation before live call and form acceptance"),
            roadmap + "\n| `wasm-i4c.5` | Decide historical PR disposition |\n",
        ):
            with self.assertRaises(AssertionError):
                self._assert_historical_disposition_and_parked_mission_planner(mutated)

    def test_agent_contract_adr_is_accepted_and_linked(self):
        adr = ROOT / "docs/adr/0004-http-json-agent-contract.md"
        self.assertTrue(adr.is_file())
        adr_text = adr.read_text(encoding="utf-8")
        self.assertRegex(
            adr_text,
            r"\A---\r?\nstatus: accepted\r?\n---(?:\r?\n|\Z)",
        )
        readme_path = ROOT / "README.md"
        roadmap_path = ROOT / "docs/project-status-and-roadmap.md"
        readme_text = readme_path.read_text(encoding="utf-8")
        roadmap_text = roadmap_path.read_text(encoding="utf-8")
        for document, text in ((readme_path, readme_text), (roadmap_path, roadmap_text)):
            with self.subTest(document=document):
                targets = rendered_link_destinations(text)
                self.assertIn(adr, {local_target(document, target) for target in targets})

        for mutated_roadmap in (
            roadmap_text.replace(
                "[ADR 0004](adr/0004-http-json-agent-contract.md)",
                "![ADR 0004](adr/0004-http-json-agent-contract.md)",
            ),
            roadmap_text.replace(
                "[ADR 0004](adr/0004-http-json-agent-contract.md)",
                "![[ADR 0004](adr/0004-http-json-agent-contract.md)](provider-capabilities.md)",
            ),
        ):
            self.assertNotIn(
                adr,
                {local_target(roadmap_path, target) for target in rendered_link_destinations(mutated_roadmap)},
            )

        self._assert_contract_decision_consistency(readme_text, roadmap_text)
        with self.assertRaises(AssertionError):
            self._assert_contract_decision_consistency(
                readme_text.replace("is the supported POC", "is unsupported"),
                roadmap_text,
            )
        with self.assertRaises(AssertionError):
            self._assert_contract_decision_consistency(
                readme_text,
                roadmap_text + "\n| `wasm-i4c.3.7` | Decide WIT versus HTTP/JSON |\n",
            )

    def test_commonmark_edge_mutations_fail_integrity_assertions(self):
        readme_path = ROOT / "README.md"
        readme = readme_path.read_text(encoding="utf-8")

        # 1. Unclosed parentheses turn required links into plain text.
        broken_readme = readme.replace(
            "(docs/project-status-and-roadmap.md)",
            "(docs/project-status-and-roadmap.md",
        ).replace(
            "(docs/development-coordination.md)",
            "(docs/development-coordination.md",
        )
        rendered_targets = set(rendered_markdown_destinations(broken_readme))
        self.assertNotIn("docs/project-status-and-roadmap.md", rendered_targets)
        self.assertNotIn("docs/development-coordination.md", rendered_targets)

        # 2. Nesting an inline link inside the roadmap link's label deactivates the outer link.
        nested_outer_readme = re.sub(
            r"\[([^\]]+)\]\(docs/project-status-and-roadmap\.md\)",
            r"[\1 [inner](README.md)](docs/project-status-and-roadmap.md)",
            readme,
            count=1,
        )
        self.assertNotEqual(nested_outer_readme, readme)
        self.assertNotIn(
            "docs/project-status-and-roadmap.md",
            set(rendered_markdown_destinations(nested_outer_readme)),
        )

        # 3. Escaped backticks and cross-paragraph backticks expose broken links.
        escaped_backtick_doc = readme + "\n\\` [broken](reviewer-missing-doc.md) `\n"
        self.assertIn(
            "reviewer-missing-doc.md",
            unresolved_local_targets(readme_path, escaped_backtick_doc),
        )
        cross_para_backtick_doc = (
            readme + "\n`unclosed\n\n[broken2](reviewer-missing-doc-2.md) `\n"
        )
        self.assertIn(
            "reviewer-missing-doc-2.md",
            unresolved_local_targets(readme_path, cross_para_backtick_doc),
        )

        # 4. Double-encoded HTML entity `&amp;#47;` renders `docs&#47;...` (`path = 'docs&'`), NOT `docs/...`.
        double_entity_doc = (
            readme + "\n[broken](docs&amp;#47;project-status-and-roadmap.md)\n"
        )
        self.assertIn(
            "docs&#47;project-status-and-roadmap.md",
            unresolved_local_targets(readme_path, double_entity_doc),
        )

    def test_commonmark_parser_handles_nested_brackets_comments_code_and_references(self):
        text = (
            '[inline](path/file.md#section "title") ![image](<images/a b.png>)\n'
            "[nested](path/a(b).md) [escaped](path/a\\(b\\).md)\n"
            "[docs [runtime [details]]](deep/nested.md)\n"
            '[reference][ref]\n\n[ref]: ../file%20name.md "title"\n'
            '[unused-ref]: unused/only-def.md "unused"\n'
            "<!-- [commented](comment/ignored.md) -->\n"
            "`[not a link](missing.md)`\n```\n[example](missing.md)\n````\n"
            "~~~\n[example](missing.md)\n~~~~\n"
        )
        self.assertEqual(
            list(rendered_markdown_destinations(text)),
            [
                "path/file.md#section",
                "images/a%20b.png",
                "path/a(b).md",
                "path/a(b).md",
                "deep/nested.md",
                "../file%20name.md",
            ],
        )
        self.assertIn("unused/only-def.md", list(all_markdown_destinations(text)))
        self.assertNotIn("comment/ignored.md", list(all_markdown_destinations(text)))
        self.assertEqual(
            local_target(ROOT / "docs/test.md", "../file%20name.md#x"),
            ROOT / "file name.md",
        )
        for target in ("https://example.com/a", "//example.com/a", "#section", "/absolute"):
            self.assertIsNone(local_target(ROOT / "README.md", target))


if __name__ == "__main__":
    unittest.main()
