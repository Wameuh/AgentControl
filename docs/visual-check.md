# Visual check: before/after review of the client UI

One command captures the client's key screens before and after a change,
isolates what moved, has a vision model review it, and returns localized
findings.

```bash
cd client && npm run visual-check
```

Run it before opening a UI PR. It compares your working tree (uncommitted
changes included) with the merge-base of `origin/next_release`.

## Worker loop

1. Change the UI, run the command.
2. Read `visual-check/report.md`. Each finding names the capture, the CSS
   selector, the box and a crop you can open.
3. Fix, run again. The base and unchanged verdicts come from the cache.
4. Paste `report.md` in the PR body.

| Exit | Verdict | Meaning |
| --- | --- | --- |
| 0 | `ok` | Nothing serious introduced. "À vérifier" may still list minor points |
| 1 | `echec` | At least one `bloquant` or `majeur` finding introduced by the change |
| 2 | `incomplet` | A capture failed on either side, the judge was unavailable, or the call cap was reached. **Not a pass**: fix the cause, or state the gap in the PR |
| 3 | none | Bad option, missing build, or the tool itself broke |

While iterating, narrow the run with `--only session,permission`. All
options are in the header of `client/tests/visual-check.mjs`.

A full run takes about 2.5 minutes the first time on a given base, then
1 to 2 minutes. Delegate it like any other wait (`ac-wait`, background
task) rather than blocking a turn.

**You disagree with a finding?** Write the trade-off in the commit message
and run again: the judge reads the full messages as the stated intent
("the label gives way to an icon below 380 px"). If it still objects, keep
the finding in the PR body with one line of justification. The reviewer
decides, not the tool.

## What it does

1. **Capture.** `dist/` of the merge-base and of HEAD, served locally and
   driven by the *same* harness (`tests/gallery/`). Clock, randomness,
   timezone, animations and background are frozen, so equal builds give
   equal pixels. No reference image is committed: the base is rebuilt on
   the same machine and cached by SHA.
2. **Diff.** By 16 px tiles, plus the computed style of text (colour, size,
   place), which catches shifts too faint for the pixel threshold. An
   unchanged screen is never judged. A change that looks the same on several
   screens (the sidebar) is judged once.
3. **DOM checks.** Exact, no model: overflow (the gallery lint) and WCAG
   contrast against the pixels actually painted behind the text.
4. **Judge.** `claude -p`, no tools, JSON constrained by a schema. One call
   per changed screen, all its themes and widths together, before and
   after. The commit messages are given as the stated intent.
5. **Verdict.** Findings are anchored to a DOM element, attributed, merged
   across screens.

A finding is **introduced** if it was absent from the "before" image, or
clearly less serious there, *and* its box touches changed pixels. The exact
checks follow the same rule on measures: a contrast going from 3.2:1 to
2.5:1 is introduced, while renaming a class or wrapping an element does not
turn its old defects into new ones. Pre-existing defects are listed but
never fail the run.

A screen the base harness did not know is **new**: it is reviewed in full
and everything on it counts as introduced. A known screen whose reference
could not be captured is a **gap**, exit 2: it is still reviewed in full, but
its findings have an undetermined origin and do not block.

A finding below 0.5 confidence, or quoting text that is not on the page, is
reported as "à vérifier" and does not block. Text cut by an area that
scrolls is capped at `mineur`.

## How far to trust it

Measured on 2026-12-27, exact checks replayed on 2026-12-29:

- **Same build captured twice**, minutes apart: 0 of 75 screens changed.
- **Past visual-fix PRs replayed backwards** (#552, #554, #555, #558, #559,
  #562), so that the defect comes back: 6 of 6 fail, on the right defect.
- **Accepted UI PRs replayed forwards**: 10 of 11 pass. The other one,
  #552, fails on a badge at 2.95:1 that #555 later fixed. Five of the
  eleven (#553, #585, #604, #605, #606) were never used to tune anything;
  they took 2 to 9 calls each, 0.09 to 0.52 $ of API-equivalent quota.
  On #553, six captures were refused because that build predates the
  screens they show: the real command would have exited 2 there.
- **Calibration** (injected defects and harmless changes, see below):

| Model | Defects caught as expected | Harmless changes accepted | Per call |
| --- | --- | --- | --- |
| `opus` (default) | 11/11 | 24/24 | ≈ 0.04 $ |
| `sonnet` | 10/11 | 6/6 | ≈ 0.03 $ |
| `haiku` | 18/22 | 12/12 | ≈ 0.002 $ |

Sonnet's miss was an anchoring bug, fixed since and re-checked on that case
only. Haiku sees most defects but underrates some. It is a cheap choice while
iterating (`--model haiku`); keep the default for the run that goes in the
PR.

## Findings format

`visual-check/findings.json`; `report.md` and `report.html` derive from it.

```json
{
  "id": "vc-3a9c1e",
  "blocking": true,
  "severity": "bloquant",
  "category": "contraste",
  "origin": "introduit",
  "source": "vision+dom",
  "confidence": 0.98,
  "capture": "real/claude/desktop-light/permission",
  "also": [],
  "box": { "x": 923, "y": 733, "w": 359, "h": 44 },
  "selector": "#perm-dock > div.pd-card > div.pd-opts > button.pd-primary",
  "text": "Autoriser une fois",
  "title": "Libellé du bouton principal invisible",
  "observed": "…",
  "crop": "crops/vc-3a9c1e.png",
  "crop_before": "crops/vc-3a9c1e-avant.png"
}
```

- `severity`: `bloquant` · `majeur` · `mineur`
- `category`: `troncature` · `debordement` · `chevauchement` · `contraste` ·
  `alignement` · `etat-vide` · `theme` · `mise-en-page` · `regression`
- `origin`: `introduit` · `preexistant` · `indetermine` (no usable
  reference) · `audit` (no comparison)
- `source`: `vision` · `dom` · `vision+dom`
- `capture`: `scenario/agent/view-theme/screen`; `box` in CSS pixels
- `id` is stable between runs as long as the defect stays on the same element

The top level also carries `verdict`, `stats`, `gaps` (what was not
covered and why), `added` (new screens) and `screens` (one sentence per
changed screen).

## Cost and data

- The judge runs through the `claude` CLI of the machine and spends its
  quota. The cap is 24 calls per run, retries included (`--max-calls`); past
  it the run is `incomplet` and lists the screens left out.
- Captures come from the mock (`tauri-mock.js`, `ui-scenario.js`): fictional
  data only. They are sent to Anthropic by the judge. Never point this tool
  at a live daemon: session names and conversations would leave the machine.
- `--judge none` sends nothing: pixel diff and DOM checks only.

## Maintaining it

- **New screen.** Add it to `client/tests/gallery/screens.mjs`. Mark it
  `key: true` if every UI PR should cover it, and give it an `expect`: the
  proof that the capture shows the state its title announces. Without one,
  a mock that drifts from the client renders another screen and stays green.
  It is mandatory on key screens, and must hold for every agent: the
  `ui-lint` CI job walks all of them.
- **Judge too strict or too lax.** Edit `client/tests/visual/rubric.md`
  (what counts as a defect, severities, deliberate design choices).
- **After touching the rubric, the default model or the thresholds**, run
  the calibration. It injects known defects and harmless changes, then goes
  through the same analysis:

  ```bash
  cd client && npm run build && node tests/visual-calibration.mjs
  ```

- `node tests/visual-check-test.mjs` covers diff, attribution, verdict and
  judge protocol without a browser or a model (runs in the `js` CI job).
- **Full audit** without comparison, for a periodic review of every key
  screen: `npm run visual-check -- --audit --max-calls 40`.

## Limits

- It judges static screens. Hover, focus, transitions and the on-screen
  keyboard are not covered.
- Only what the mock can show is covered.
- The judge is a model: severity near the `majeur`/`mineur` line can vary
  between runs. The DOM checks do not vary.

## Later: CI

Not enabled. The command is ready for it:

- **First step, no secret:** an advisory job running
  `node tests/visual-check.mjs --judge none` after the build, with
  `fetch-depth: 0` for the merge-base and `visual-check/` uploaded as an
  artifact. Reviewers get before/after images, and introduced overflow or
  contrast faults fail the job.
- **Then the judge,** if the first step proves useful: install the `claude`
  CLI and provide its credentials as a secret. Same-repo branches only,
  since fork PRs must not reach the secret. Keep it advisory while its false-alarm
  rate is measured on real PRs.
