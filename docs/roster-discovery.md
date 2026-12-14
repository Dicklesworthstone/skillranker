# Harness root discovery (P2)

`src/roster/discovery.rs` enumerates the skill files a *selected* harness could
load right now. It does not parse frontmatter (`sr-roadmap-l1i.3.3`), resolve
identities or collisions (`.3.5`), or revalidate a decision's dependencies
(`.3.11`). Reads of candidate bytes go through the authorized-read primitive
(`.3.1`), which repeats every containment check.

## Only declared roots, never a union

A `DiscoveryPlan` carries one `HarnessId` and the roots that harness's adapter
declares. Building a Claude Code plan yields the personal root
(`<home>/.claude/skills`) and project `.claude/skills` roots from the starting
directory through its nearest repository or worktree boundary, inclusive.
This follows [Claude's documented startup discovery](https://code.claude.com/docs/en/skills#where-skills-live).
It never adds `.codex/skills`, `./skills`, `/mnt/skills`, sibling projects, or
unvisited descendants. Each root is opened once into an `AuthorizedRoot`, so
the descriptor, not the name, anchors the content walk.

The process environment can select one personal profile with
`CLAUDE_CONFIG_DIR=/absolute/profile-directory`. This replaces the personal
`.claude` directory: skill discovery uses its `skills/`, automatic session
selection uses its `projects/`, and skill overrides and managed hook installation
use its `settings.json`. The profile does not relocate workspace `.claude`
directories or SkillRanker's own configuration, ledger, cache, and allowance.
The override follows Claude's documented [personal directory](https://code.claude.com/docs/en/claude-directory)
and [environment-variable](https://code.claude.com/docs/en/env-vars) contracts.

The override is a trusted process input, captured with the ranking invocation.
SkillRanker does not evaluate `env` blocks in project files or infer a profile
from a transcript. It accepts one absolute UTF-8 path up to 4,096 bytes, without
parent components, controls, or bidirectional characters. An empty or invalid
explicit value refuses the Claude operation; an absent or unreadable selected
profile never redirects to `~/.claude`. Other explicitly selected harnesses keep
their own configured inventories, even when the unused Claude override is invalid.

The existing bounded readers apply to the selected directory. Personal settings
links must remain within that profile; project settings keep their separate
workspace containment rules. Provider admission and publication reopen the same
selected profile, so a new restriction or changed skill invalidates prepared
work. Roster snapshots keep distinct personal-profile namespaces.
`sr roster --json`, `sr doctor`, and `sr doctor --config` identify whether the
personal source is `CLAUDE_CONFIG_DIR` or `HOME/.claude` without printing its path.
These filesystem checks do not qualify an installed Claude version or plugin inventory.

Ancestor scope is established first with a metadata-only search of at most
64 directories, including the starting directory. The nearest `.git` directory
or regular file is the boundary. A `.git` file is never read or followed to
another checkout. The starting directory must exist and have an unambiguous
canonical path before ancestor discovery is permitted. A symlinked marker,
unreadable marker, unknown repository, or exhausted bound retains only the
current project root and reports `claude_code.project-ancestors` as
`SourceNotEnumerated`. No ancestor skill content is opened before the boundary
is established.

The current workspace retains source `claude_code.project`, preserving the
authority of existing relative-path manifests. Each added ancestor uses a
stable hash of its canonical directory in `claude_code.project-ancestor.*`.
An ancestor therefore keeps its source when another deeper directory is used
as the starting workspace; becoming the starting workspace itself uses the
legacy current-root source. All project roots have equal priority, below the personal root.
Distinct files with the same invocation remain ambiguous and are withheld;
this build does not invent nearest-directory precedence or synthesize Claude's
qualified nested invocation names. Unique ancestor skills are available for
ranking and exact local requests.

`claude_code_plan` additionally declares Claude's plugin and managed sources as
**not enumerated by this build**. That keeps the result honestly partial instead
of implying a complete inventory of what Claude can load.
It does not infer linked-worktree fallback to another checkout, dynamically
activated descendants, additional session directories, or plugin visibility
from installed files.

| Outcome | Result | Partial? |
| --- | --- | --- |
| Optional root absent | `RootMissing` | No, this is normal |
| Configured root unreadable or not a directory | `RootUnreadable` | Yes |
| Documented source this build does not enumerate | `SourceNotEnumerated` | Yes |
| Directory unreadable mid-walk | `DirectoryUnreadable` | Yes |
| Symlinked directory | `SymlinkedDirectorySkipped` | Yes |
| Depth bound reached | `DepthLimitReached` | Yes |
| Entry or byte ceiling reached | `EntryLimitReached` / `ByteLimitReached` | Yes |

A partial pass can never support a global "no skill exists" claim.

## Claude skill overrides

Claude discovery and authorized file manifests apply `skillOverrides` before
building the recommendation roster. SkillRanker reads `settings.json` in the
selected personal profile, the starting workspace's `.claude/settings.json` and
`.claude/settings.local.json`, and the nearest proven repository root's
`.claude/settings.local.json`. A malformed or unreadable settings file stops
resolution. Each file has a 256 KiB read limit.

| Setting | Effect |
| --- | --- |
| `on` or absent | Existing invocation and frontmatter restrictions apply. |
| `name-only` | The skill can be selected by name. Descriptions, body text, tags and phases are withheld from ranking, including experiments. |
| `user-invocable-only` | An explicit request can resolve a manual-only reference when frontmatter allows user invocation. Automatic advice excludes the skill. |
| `off` | Automatic and explicit invocation are both disabled. |

The strongest restriction wins across these files and all names observed for
the same physical skill in the selected inventory. A setting can also match
its display name, derived from frontmatter or the document heading. This conservative merge keeps user restrictions in force
when project settings change. `sr roster --json` reports `prose_withheld`, and
roster snapshot diffs report changes to that restriction even when the skill
file is unchanged. Support covers the local files listed above. Launch-time
settings, managed policy, and plugin inventories remain outside this adapter's
verified scope.

## Configured roots for normalized contexts

`configured_roots_plan` keeps the normalized context's actual harness and opens
only effective `roster.roots`. It does not inherit `.claude/skills`, Codex roots,
or another harness's implicit inventory. The shared root-opening boundary keeps
project-relative paths inside the workspace, permits trusted absolute roots,
deduplicates directory aliases, and retains the existing file/count/byte bounds.

Configured files use `<skill-name>/SKILL.md`. Their local names can be resolved
and suggested, but all configured roots have equal priority: distinct same-name
files are ambiguous, with no guessed shadowing rule. Rank uses the internal
`configured-direct-layout-unverified` label for this local layout and reports
`visibility: unverified` with a loading/precedence caveat. It does not claim a
verified native harness adapter. The rest of the harness inventory is declared
unenumerated, so coverage stays partial. Publication reopens exactly the same
configured scope and revalidates membership, content, restrictions and policy.

Claude sessions retain their documented roots and existing lower-priority
configured extensions. An explicit roster still replaces discovery and retains
its existing import/authorization contract. Other normalized harnesses without
configured roots continue to require an explicit inventory.

## Bounded, descriptor-based enumeration

Every directory is listed through its own descriptor, and children are opened
relative to it with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`. Symlinked
directories are not descended: a link that replaces a directory mid-walk is
refused rather than followed, which also means cycles cannot occur. Entry types
come from `readdir` where the filesystem supplies them and from
`fstatat(AT_SYMLINK_NOFOLLOW)` where it does not.

A directory below a root that holds the skill file is one skill, so its other
subdirectories (references, scripts, assets) are not descended: they are that
skill's own files, never further skills. Roots and container directories
without a skill file are still descended, so a nested skill file there is still
a candidate. On a measured personal root this walked 278 of 1,281 directories.

`DiscoveryLimits::defaults()` are the plan's documented ceilings: 10,000 entries
examined and 32 MiB of candidate bytes (`DISCOVERY_FILES` and
`DISCOVERY_PARSED_BYTES`), plus `MAX_ROOT_DEPTH` (8) directory levels. Reaching
any ceiling stops enumeration, records the diagnostic and marks the pass
partial. Tests drive the same code paths with small injected limits and separately
assert that the defaults equal the documented values.
These ceilings apply to all discovered roots together, including ancestors;
each root does not receive a new budget. Production plan construction also
checks deadline/cancellation before and after filesystem operations. A stopped
plan is discarded rather than returned as an incomplete but usable authority.
Publication rebuilds the same bounded scope, so changed ancestor content, new
skills, or a nearer repository marker invalidate the captured dependencies.

## Candidates

A candidate names one file whose name equals the root's declared skill file
(`SKILL.md` for Claude). It carries its source, kind, priority, visibility, the
path relative to its root, the local path, `(device, inode)` identity and size.
Candidates are ordered by priority descending, then source, then relative path.
Claude's documented precedence is enterprise > personal > project, so user
(personal) roots precede project roots deterministically.

A symlinked *skill file* is a candidate, flagged `via_symlink`, because the
authorized read still decides whether its target lies inside an authorized root.
A symlinked *directory* is skipped, as above.

Visibility is whatever the adapter declared: a generic configured root with no
load contract stays `Unverified`, and discovery never upgrades it.

## Deliberate limits

- Unix only, like the authorized-read primitive.
- Plugin, managed and legacy sources are disclosed rather than guessed.
- A pass is an observation at a moment, not a freeze; the harness still
  validates its own later load.
- Diagnostics name a `SourceId` only. No path, entry name, link target or file
  content appears in them.

## Verification

`tests/roster_discovery.rs` builds real trees and covers: documented Claude
roots only with no cross-harness union and no unproven ancestor traversal; personal (user)
before project precedence; unenumerated sources forcing partial; missing (normal) versus
unreadable (partial) roots; entry, byte and depth ceilings, each with a
generous-bound success twin; symlinked directory skipped while a symlinked skill
file is flagged and shares its target's inode; only the declared file name
matching, with a second declared name finding a disjoint set and invalid names
rejected; generic roots keeping `Unverified` visibility; and diagnostics
containing no path or content canary.

`tests/roster_ancestor_discovery.rs` covers nested startup, stable source IDs,
personal precedence, nested repositories and worktree marker files, unknown or
unsafe boundaries, the inclusive search ceiling, ambiguous and malformed
ancestors, aggregate discovery budgets, explicit manifest replacement,
publication revalidation, and real offline CLI resolution from a deep working
directory.
