# Explicit roster import (P2)

`src/roster/import.rs` validates an explicit `--roster FILE` inventory. An
explicit roster replaces candidate *enumeration*: discovery is not run, and
nothing on disk that the manifest omits is added. It does not replace
permissions or path validation. Every ID, path, digest and eligibility claim in
the manifest is untrusted until the selected adapter derives the same value from
the bytes it actually reads.

`sr rank --roster FILE` and `sr observe --roster FILE` use this boundary to
select an inventory within the context's authorized roots. A manifest cannot
select a different harness for that context or grant access to new directories.

## Manifest schema

```json
{
  "schema": "sr.roster.v1",
  "harness": "claude_code",
  "mode": "authorized_files",
  "skills": [
    {
      "source": "claude_code.project",
      "path": "review/SKILL.md",
      "invocation": "review",
      "content_hash": "<64 lowercase hex BLAKE3 digest>",
      "agent_invocable": true,
      "user_invocable": true
    }
  ]
}
```

Every object rejects unknown and duplicate keys. There is no field for
visibility, precedence or priority: those come only from the adapter.
`harness` must equal the selected context's harness when ranking or observing.
Description inspection has no context: `sr doctor --descriptions --roster FILE`
validates the header's harness identity, then uses the same source plan and
full manifest validation as ranking. The header grants no root access.

| Record field | `authorized_files` | `synthetic_text` |
| --- | --- | --- |
| `source`, `path` | Required | Rejected |
| `text` | Rejected | Required, at most 256 KiB |
| `invocation` | Optional claim | Required |
| `id`, `content_hash`, `agent_invocable`, `user_invocable` | Optional claims | Optional claims |

An omitted claim is derived; a present claim must equal the derived value.

## Authorized files

`import_authorized(bytes, plan, overrides, cx, clock)` takes the selected
adapter's `DiscoveryPlan` and the same trusted restrict-only overrides that
discovery uses. Claude contexts use the existing Claude root and precedence
plan. Other normalized harnesses and the supported manual native inputs use
explicitly configured direct-layout roots only. Their plans must contain at
least one configured project or trusted-user root; implicit native, plugin, or
managed roots are refused with `UnsupportedHarness`. This is a portable file
contract, not evidence that a native harness loads the selected files.

For each record:

1. `source` must name a root the plan declares *and opened*. Other harnesses'
   sources, and Claude's plugin and managed sources (which this build does not
   enumerate), are `UnknownSource`.
2. `path` must be relative with plain components. Absolute paths, empty
   components, `.` and `..` are refused before any filesystem access.
3. The path must have the direct `<name>/SKILL.md` layout, via the same helper
   discovery uses. The invocation name and the stable ID are derived exactly
   as discovery derives them, so an imported record and a discovered record for
   one file have equal IDs.
4. Two records resolving to one ID are a `DuplicateDefinition`.
5. A symlinked skill directory is refused, as discovery refuses to descend
   one. The file is then read through `AuthorizedRoots`, so a symlinked
   `SKILL.md` may resolve only into an authorized root. FIFOs, devices and
   oversized files are refused.
6. The digest of the bytes read must equal any `content_hash` claim. After
   collision resolution, the effective restrictions (frontmatter, trusted
   overrides and same-file folding) must equal any eligibility claim. A
   manifest can neither grant eligibility the file or the settings withhold nor
   hide a restriction.

For a Claude file inventory, import checks the exact invocation slot in any
omitted root with competing precedence. If a project record names `review`
and a personal `review/SKILL.md` exists, the project-only manifest fails
with `UnprovenPrecedence`. Include the winner to resolve the name. Omitted
lower-priority definitions and unrelated names stay outside the inventory.
The same check runs when ranking reopens the manifest for publication.

Import is all-or-nothing: the first failing record rejects the manifest. A
successful import is complete for the declared inventory
(`is_partial() == false`); it does not establish complete native discovery.
The selected plan supplies visibility and precedence. Configured roots have
equal priority, so distinct same-name files remain ambiguous. CLI results label
the current provisional Claude and configured-root contracts as
`visibility: "unverified"`.

## Export a portable inventory

`sr roster --export-manifest FILE --harness NAME` creates a private
`sr.roster.v1` manifest from the configured `roster.roots`. `NAME` is a bounded,
validated harness identity and must exactly match the normalized context used
for ranking or observation. Use `codex` or `pi_agent_rust` for their supported
manual native transcript inputs. Other names select the portable normalized
boundary; they do not enable a new native transcript reader or discover its
inventory.

```bash
sr roster --export-manifest selected.json --harness custom_agent --include-skill review
sr rank --context context.json --roster selected.json --dry-run
sr doctor --descriptions --roster selected.json --json
```

Here `context.json` declares `"harness": "custom_agent"`, and `roster.roots`
already authorizes the directory containing `review/SKILL.md`. Repeat
`--include-skill` to choose a subset; omit it to export all valid direct-layout
files in the configured roots. Missing selected names, incomplete enumeration,
and invalid selected files fail before publication. Exports use owner-only
permissions and never overwrite a destination.

The exported file grants no lasting root access. Import reopens the currently
authorized roots and validates the files; removing a root's authorization can
make an earlier export unusable. Project roots cannot escape the workspace
through directory symlinks. Manual-only restrictions and exclusions still apply
after import. Imported observations retain normalized producer/session
provenance and cannot claim native exposure attribution.

## Synthetic text

`import_synthetic(bytes, harness)` accepts a `synthetic_text` manifest for
offline evaluation. Records are parsed with the same frontmatter parser, get
stable IDs from the `synthetic.text` namespace and their invocation name, and
must use unique names. The result is a `SyntheticRoster`. It has no load
target, no advisory view, no exact resolution and no conversion into a
`ResolvedRoster`, so synthetic input cannot become live hook advice.
`import_authorized` refuses a synthetic manifest with `ModeMismatch`, and the
reverse is also refused.

## Bounds

| Bound | Value | On overflow |
| --- | --- | --- |
| Manifest bytes | 32 MiB (`EXPLICIT_ROSTER_JSON_BYTES`) | `TooLarge`, before parsing |
| Records | 10,000 (`EXPLICIT_ROSTER_RECORDS`) | `TooManyRecords`, at record 10,001 |
| Nesting | Fixed schema depth 3, below the 64 ceiling | `Malformed` |
| One skill file or text | 256 KiB | Record `TooLarge` |
| Total skill bytes read | 32 MiB (`DISCOVERY_PARSED_BYTES`) | `ByteBudget` |

`read_roster_file` reads the manifest itself as a bounded regular file; any
symlink in it must stay under the file's own directory. Parsing is typed and
streaming: records are counted as they arrive rather than after the whole array
is built. Authorized import checks the invocation deadline and cancellation
before each record and read; synthetic import is pure CPU work over the
already-bounded manifest and takes no clock.

## Errors

`ImportError` carries a record index and a kind: never a path, name, digest,
link target, rejected key or content. `kind()` maps every failure to
`unusable-roster` (exit 5), a deadline to `timeout`, and returns `None` for
cancellation, which follows the signal path.

## Verification

`tests/roster_import.rs` builds real trees and covers:

- a verified inventory whose IDs equal discovery's, which keeps personal-over-project shadowing and never adds unlisted files;
- escaped paths (lexical, symlink target, symlinked directory), FIFOs and missing files, with a symlinked-file success twin;
- duplicate definitions and keys;
- false content, digest, invocation, ID and eligibility claims, including attempts to override frontmatter or trusted settings, with honest counterparts;
- harness, source and mode mismatches;
- malformed and deeply nested input;
- the byte and record ceilings at exactly the limit and one past it;
- synthetic evaluation-only import;
- diagnostics free of path and content canaries;
- bounded manifest file reads and cancellation.

`tests/portable_roster_manifests.rs` exercises the real CLI and filesystem for
portable export, selected-subset ranking and description inspection, exact
harness/source rejection, restriction and root-authorization preservation, and
imported observation idempotence/cursor isolation. These fixtures do not
establish installed-harness conformance; runtime verification results belong
to the revision's test receipt.
