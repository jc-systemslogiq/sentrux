# CLI Advisor

Sentrux can run as a local architecture advisor without sending source code to any hosted service. The CLI scans the working tree, applies `.sentrux/exclude`, computes structural metrics locally, and prints either human text or JSON for agents and repo scripts.

## Commands

```bash
sentrux debt . --limit 10
sentrux debt . --limit 10 --format json
sentrux diagnostics . --limit 10 --format json
sentrux file-detail . path/to/file.ts --format json
sentrux what-if . --remove-file path/to/file.ts --format json
sentrux what-if . --remove-edge from.ts:to.ts --format json
sentrux what-if . --move-file old/path.ts:new/path.ts --format json
sentrux what-if . --add-edge from.ts:to.ts --format json
sentrux what-if . --break-cycle a.ts,b.ts,c.ts --format json
sentrux what-if . --cut-cycles --format json
sentrux gate --save .
sentrux gate .
```

## Recommended Agent Loop

1. Run `sentrux debt . --format json` before choosing refactoring targets.
2. Inspect the top target with `sentrux file-detail . <path> --format json`.
3. Use `sentrux what-if` for dependency removals, file moves, or cycle breaks before editing.
4. Make a small refactor with characterization tests.
5. Run `sentrux gate .` to make sure structural metrics did not regress.
6. Run the repo's normal quality gate before completion.

## Interpreting Targets

- `god_file`: high fan-out; usually too much orchestration or too many dependencies.
- `hotspot`: high fan-in; many files depend on it, so changes need stable APIs and focused tests.
- `complex_function`: high cyclomatic complexity; split decisions from IO and state changes.
- `long_function`: large function body; extract cohesive helpers after adding tests.

## Modules and Depth

A module is a directory up to two levels below the source directory, for example `src/features/orders`. In a monorepo the depth counts from the source directory of each package, so `web/src/features/orders` and `web/src/features/users` are two modules. Files directly in a source directory are a module each.

The depth is the length of the longest dependency chain, with every import cycle counted as one step. `check` and `diagnostics` print that chain as the critical path; `diagnostics --format json` has it in `summary.max_depth_path`.

## What-If Semantics

`sentrux what-if` exits 0 when the simulation runs successfully. It does not fail merely because the proposed change is neutral or worse. Inspect the JSON `improved` field and the `_before` and `_after` pairs before deciding whether to edit: `score`, `max_level`, `max_blast`, `cycles`, `coupling`, `cross_module_edges` and `boundary_violations`. `improved` is true if something gets better and nothing gets worse. For that verdict:

- A larger depth is worse, unless the change also lowers the number of cycles: a broken cycle turns from one step into a chain.
- Layer and boundary violations count separately for errors and warnings, so a resolved warning does not make up for a new error.
- `score` and `coupling` are ratios to the number of imports, so a difference that only comes from adding or removing an import does not count.

Further details:

- With a `.sentrux/rules.toml`, the layer and boundary rules are checked before and after. `added_boundary_violations` and `resolved_boundary_violations` list the difference. Without one, the violation counts are `null`.
- `--move-file` keeps the imports of the file and changes its module. The old path must be a scanned file. The new path must not exist, neither among the scanned files nor on disk.
- Paths are relative to the scan root; `./a.ts` and `a.ts` are the same file. Absolute paths and paths outside the root are refused.
- `--break-cycle` removes one import from a cycle among the named files. `--cut-cycles` removes a small set of imports that together break every runtime cycle. `cut_edges` lists what was removed.
- `warnings` says why an action may not do what you meant, such as an import that does not exist.

The `--remove-edge`, `--add-edge` and `--move-file` flags use `left:right` pairs and are intended for repo-relative Unix-style paths. Paths containing literal `:` are not supported by this first CLI version.

## Repo Setup

Use `.sentrux/exclude` for generated, archived, vendored, or retired paths. `sentrux compare` applies the exclude list of the base to both sides, so a change cannot hide its own files; an edit to the list counts from the next comparison on. A change that puts every file it touches back to one earlier commit of the last 30 days always passes, so a rollback is never blocked; the output names that commit and lists what is worse again.

To accept a worse result on purpose, say so in the message of a commit in the compared range:

```
Sentrux-Accept: src/report.ts::renderRow because the split comes with the new table next week
```

Copy the target from the report: `file::function` for a function, or the file for a god file or an import cycle. A long line may continue on lines that start with a space, and a long target may break after `/` or `::`. The report lists what was accepted, with the commit and the reason, so a reviewer sees it. An entry without a reason, or one that matches no failure, is reported and has no effect. Boundary and layer rules cannot be accepted this way; change `rules.toml` instead. Removing `.sentrux/rules.toml`, or every rule in it, fails the comparison and cannot be accepted either. A squash merge must keep the line if a later check compares the squashed commit.

 Use `.sentrux/rules.toml` for boundaries and baseline-oriented thresholds. Keep `sentrux gate` strict for regressions and keep `sentrux debt` advisory so existing debt remains visible without blocking every build.
