# Antipatterns

> Symptom-first lookup: start from what looks wrong, get to the rule.
> Load alongside `13-audit-rubric.md` in Workflows C and D — the rubric gives the procedure, this gives the diagnosis.

The chapter references are organized by principle, which is right for learning and wrong for diagnosis: when something looks off you rarely know which principle it violates. This file inverts the index.

---

## Part 1 — Machine-generated UI

These are the failure modes of LLM-written interfaces specifically. They matter more than the rest of this file for two reasons: they are extremely consistent, and the model producing the interface is usually the one auditing it, so they are the findings most likely to be missed.

**Run this section first when reviewing any AI-generated UI.**

| # | Tell | Why it happens | Rule | Fix |
|---|---|---|---|---|
| 1 | **Indigo/violet primary on a project with no such brand** | Popular framework docs and example corpora often default to indigo; proximity to examples beats distant instructions | `§1.4.2` | Resolve `{primary}` from the project's actual tokens. If none exist, ask — don't default |
| 2 | **Blue→purple or purple→pink gradients** | Same corpus effect; these gradients are everywhere in generated marketing pages | `§8.3.1` | **Two hues no more than ~30° apart.** Blue→pink is ~200° |
| 3 | **Everything centered** | Center-aligned markup looks balanced in isolation, and generation happens block by block | `§4.7 §4.7.1` | Left-align anything over 2–3 lines. `text-center` on a container leaks to children |
| 4 | **One spacing value everywhere** — `gap-4`, `p-4`, `space-y-4` throughout | Uniform spacing looks tidy in code and destroys grouping | `§3.6` | **Outer > inner.** `space-y-2` within a group, `space-y-6` between |
| 5 | **Emoji as icons** | Zero-dependency and reads as friendly | `§2.7.1 §8.1` | Real icons, contrast-balanced against adjacent text |
| 6 | **Every card carries `shadow-lg`** | Shadow picked for appearance, not for z-position | `§6.2 §6.2.1` | Shadow expresses elevation: `sm` buttons, `md/lg` dropdowns, `2xl` modals |
| 7 | **Border + shadow + background change on the same element** | Each separation added independently, none removed | `§8.5` | Pick one. Usually the background difference alone |
| 8 | **Only two font sizes** — a big one and a small one | Hierarchy carried by size alone | `§2.2` | Add weight and color as levers before adding sizes |
| 9 | **Every action (row button or competing recovery CTA) is a filled primary button** | Semantic styling applied locally with no ranking; per-row primary CTAs become colored noise, and error/blocking screens showing two primary recovery buttons (e.g., "Retry" + "Repair") split user focus | `§2.8 §2.8.a` | One page-level primary CTA (`≤ 1` per screen, including error/blocking states). Choose a single primary recovery action; downgrade siblings and repeating row/inline actions to secondary/subtle variants; tertiary as a link |
| 10 | **`text-gray-500` on a colored panel** | Grey reads as "de-emphasized" without the mechanism being understood | `§2.3` | Same hue as the background, adjusted S/L |
| 11 | **No empty state** | Generated against imagined populated data | `§8.4` | Design it with the feature. **P0, not polish** |
| 12 | **Arbitrary values** — off-scale spacing or font sizes like `13px` / `15px` | The requested value wasn't on the scale, so the scale was bypassed | `§1.5 §3.2` | Nearest scale step, or promote to a token |
| 13 | **`items-center` on rows with mixed font sizes** | Vertical centering is the reflex | `§4.4` | `items-baseline` whenever sizes differ |
| 14 | **Uppercase labels with default tracking** | `uppercase` applied alone | `§4.8.2` | `uppercase tracking-wide`, always together |
| 15 | **Full-width text** | No max-width because none was asked for | `§4.3` | `max-w-prose`. **45–75 characters** |
| 16 | **Perfectly proportional responsive scaling** | `text-4xl md:text-6xl` on everything, uniformly | `§3.5` | Large elements shrink **faster** than small ones |
| 17 | **Icons in `currentColor` beside text** | Icon components inherit text color by default | `§2.7.1` | Icons a step or two softer — they cover more area |
| 18 | **Semantic colors used raw** — `text-red-600` for errors | Hue names are what the utility exposes | `§5.2.3` | `--color-danger-600`. Components never name a hue |
| 19 | **Loading spinner widens button and pushes neighbors** | Spinner inserted inline without reserved space or locked width | `§3.6` | Reserve fixed spinner slot or lock button width during loading; keep comfortable gap (`6–8px`) between spinner and label |
| 20 | **Error banner hard-clips multi-line logs** | Fixed single-line/short height without wrap or disclosure | `§4.3 §8.4` | Never hard-clip diagnostics; wrap text or put raw logs inside a collapsible detail block with a copy action |
| 21 | **Saturated bottom note overpowers body content** | Informational strip given alert-level fill saturation | `§5.6.1 §2.4` | Keep supplemental notes low-saturation and neutral so they never outrank primary content or controls |
| 22 | **Copy cites a non-existent “ghost button”** | Instructional text copied from a save-button model onto an instant-apply screen | `§2.1` | Verify every UI label cited in guidance copy exists on the current screen |
| 23 | **Toolbar mixes outlined and borderless peer buttons** | Per-button styling chosen locally instead of by action rank | `§2.8` | Use one consistent visual variant across peer actions in the same toolbar or group |
| 24 | **Card title duplicates its adjacent button label** | Same noun phrase reused for both heading and action | `§2.5` | Name the object/capability in the heading (noun) and the operation on the button (verb) |
| 25 | **Multiple notification channels fire for one action** | Inline banner/validation alert, toast, and corner card each emit independently without a single feedback source (e.g., same-copy inline error + bottom toast on one boundary clamp) | `§2.4 §8.4 §9.3` | One action or validation/clamp event produces at most one feedback channel; in-place controls (toggles, filters, sorts) need zero popup on success |
| 26 | **Rapid repeated actions stack duplicate toasts** | No logical deduplication key, so toggling off/on piles conflicting notifications | `§8.4` | Key notifications by source and replace in place instead of stacking; aggregate batch loops into one summary |
| 27 | **Long-running progress bar omits rate or stage hierarchy** | Single flat bar without throughput or phase breakdown leaves users guessing whether work is stalled | `§8.4` | Show smoothed real-time throughput (items/s, records/s, or bytes/s) and ETA; use an outer overall bar plus an inner current-stage bar for multi-phase tasks |
| 28 | **Click-to-cycle buttons (`Field: Value`)** | An ordinary button mutates enums or booleans by cycling values on repeated clicks, hiding options and causing accidental overshoots | `§2.1 §8.1` | Use a dedicated selection control (dropdown, segmented group, or switch/checkbox) that reveals the control type and current value |
| 29 | **Fake toggles & pseudo-inputs** | A binary switch is pressed into service for mutually exclusive enums, or a static read-only bar mimics an editable input field | `§2.1 §8.1` | Match control affordance to semantics: switches for binary states only, clear read-only styling for non-editable values |
| 30 | **Missing draft isolation & hidden required fields** | Create/edit flows share title or initial state; Cancel/Save dialogs mutate live state directly; built-in items look editable; new entities insert empty rows that immediately error with required fields on another tab | `§2.1 §8.4` | Distinguish create vs. edit title and state; edit an isolated draft with 100% rollback on Cancel; make built-in/protected items read-only or offer "Save as copy"; keep required fields visible on the initial view |
| 31 | **Inverted semantic color polarity & stale outcome copy** | Healthy states use warning yellow/red or conflict states fall back to neutral grey; empty/no-conflict dialogs retain warning icons, copy, or primary labels (e.g., "Ignore & launch") | `§5.2.3 §2.1` | Bind color strictly to semantic polarity (healthy ≠ warning/danger; conflict ≠ neutral); switch icon, copy, and primary button label dynamically for zero-conflict/empty outcomes |
| 32 | **Shifting sibling tab anchors, colliding row tracks & raw units** | Switching peer tabs reverses tab bar and page title order; checkbox/title/badge/action share one track causing overlap or hard clipping; zero title–subtitle gap; raw bytes/ms; mismatched preview examples; orphan grid tail rows | `§3.6 §4.3 §6.5` | Lock skeleton anchor order across sibling tabs; assign separate non-overlapping row tracks with minimum title–subtitle spacing; format bytes as KB/MB/GB and long ms as seconds; keep same-page previews consistent and balance grid/swatch columns |
| 33 | **Unfolded low-frequency helpers & alert/button sprawl** | Bulk-paste/raw-text import defaults to expanded; multiple simultaneous/consecutive alert banners (3+) stack vertically and crowd above the fold; ≥4 peer "add" buttons clutter a row | `§2.4 §8.4` | Collapse bulk-paste/raw-text import by default; aggregate multiple simultaneous/consecutive alerts into one collapsible summary banner; consolidate ≥4 sibling "add" buttons into a dropdown menu |
| 34 | **Insert-only / disable-only trap (Broken CRUD symmetry)** | Users can insert/create items (presets, rules, entries) and toggle them off, but cannot edit or delete them—leaving junk items forever without an explicit immutability rule | `§9.1` | Audit full CRUD + Toggle + Reset lifecycle for every user-manageable entity; separate protected built-ins (disable/reset/copy) from user items (full edit & delete) |
| 35 | **Irreversible destructive click or dead-end modal** | Clicking Delete/Reset wipes data immediately with no Undo or confirmation, or an edit flow lacks a clean lossless Cancel/`Esc` exit | `§9.2` | Provide Undo (preferred) or explicit confirmation naming the target; edit isolated drafts with lossless Cancel/`Esc` rollback |
| 36 | **Silent edit discard & uncalibrated friction** | Switching tabs or closing a panel silently drops unsaved input; destructive buttons sit flush against primary actions with equal visual weight | `§9.3 §9.6` | Clarify instant-apply vs. dirty save state; guard unsaved changes; keep frequent positive flows 1–2 steps while spatially separating rare destructive actions |
| 37 | **Variant-skewed responsive collapse (Floating island occludes canvas)** | Narrow-viewport auto-collapse rules bind only to docked panels, leaving floating inspector variants open over the core canvas and corner gizmos | `§3.3 §9.4` | Apply responsive collapse rules by semantic panel role uniformly across both docked and floating variants so compact viewports keep primary canvas and corner controls unobstructed |
| 38 | **Stale locale in active transient feedback** | Toasts/ephemeral notices store pre-rendered strings at emit time, leaving old-language copy visible after a runtime i18n language switch | `§9.3` | Store message keys (or clear active transient notices) so dynamic language switching immediately re-translates or dismisses stale toast copy |
| 39 | **Validation failure resets user input** | Error re-render replaces rejected/unsafe form values (e.g., URL containing credentials) with default or initial values, forcing users to retype from scratch | `§9.5` | Preserve raw user input verbatim on validation rejection so users can edit the offending segment and retry directly |
| 40 | **Tall top/collapsed chrome crowds narrow viewports** | Top or collapsed summary bar / step header retains desktop padding and multi-line wrapping at narrow widths, consuming excessive height above the fold | `§3.3.1 §3.5` | Cap top/collapsed summary bar or step header height at **≤ 20% of viewport height** on narrow viewports (`≤ 520px`) so primary content and core actions stay visible |
| 41 | **Split-brain same-screen metrics** | Preflight cards, option lists, and summary totals duplicate or hardcode capacity/status numbers independently, producing contradictory figures on the same screen | `§9.3 §2.1` | Derive every same-screen metric and status readout from a single shared state source; never duplicate literal figures across sibling regions |

**The pattern behind the pattern:** almost every entry is a *local* decision that is individually defensible and wrong in aggregate. Generation is local; design is global. That is the structural reason a generate-only flow needs the audit pass described in `SKILL.md` → *Composing with design generators*.

---

## Part 2 — Symptom → diagnosis

Start from the complaint.

### "It feels awkward / broken / illogical to use"

| Check | Rule |
|---|---|
| Can the user create/insert an item without being able to edit or delete it? | `§9.1` |
| Does Cancel/`Esc` fail to roll back, or does Delete wipe data with no Undo/confirm? | `§9.2` |
| Did an action give no feedback, or silently drop unsaved edits on navigation? | `§9.3` |
| Does a switch, button, or blur handler behave differently from user expectations? | `§9.4` |
| Are disabled buttons unexplained, or invalid inputs only caught after full submission? | `§9.5` |
| Is a frequent task buried in clicks, or a destructive button flush next to Save/Add? | `§9.6` |

### "It looks busy / noisy / cluttered"

| Check | Rule |
|---|---|
| Is everything the same size, weight and color? | `§2.1` |
| Too little white space overall? | `§3.1` |
| Was spacing added up from tight rather than removed down from loose? | `§3.1.1` |
| Borders on everything? | `§8.5` |
| Multiple elements competing for primary emphasis? | `§2.4 §2.8` |
| Depth effects over-applied? | `§6.1.4` |

### "It looks confusing but I can't say why"

| Check | Rule |
|---|---|
| **Group spacing — is outer greater than inner?** Usually this one | `§3.6 §3.6.a` |
| Headings closer to the section above than below? | `§3.6.a` |
| Mixed font sizes centered rather than baseline-aligned? | `§4.4` |
| Data presented as uniform `label: value` rows? | `§2.5` |
| Depth cues contradicting light-from-above? | `§6.1.1` |

### "It looks amateurish / unfinished / generic"

| Check | Rule |
|---|---|
| Values off the scale, so nothing quite lines up | `§1.5 §3.2` |
| Inconsistent border radius across components | `§1.4.3` |
| Browser-default bullets, checkboxes, quote marks | `§8.1` |
| No accent color anywhere | `§8.2` |
| Uniform background from top to bottom | `§8.3` |
| Pure black text; pure unsaturated greys | `§5.2.1 §5.5` |
| Everything rendered as its library default | `§8.6` |

### "The important thing doesn't stand out"

| Check | Rule |
|---|---|
| **Are you adding emphasis rather than removing it from competitors?** | `§2.4` |
| Does a supporting region have its own background, making it a peer? | `§2.4.a` |
| Multiple primary-looking actions? | `§2.8` |
| Hierarchy carried by size alone? | `§2.2` |
| Section titles sized from their tag rather than their rank? | `§2.6` |

### "The text is hard to read"

| Check | Rule |
|---|---|
| Measure outside **45–75 characters**? | `§4.3` |
| Line-height wrong for the width — wide text at 1.5? | `§4.5.1` |
| Line-height wrong for the size — large headings at 1.5? | `§4.5.2` |
| Font weight below 400? | `§2.2.b` |
| Contrast below **4.5:1** / **3:1**? | `§5.6` |
| Grey text on a colored background? | `§2.3` |
| Uppercase without added tracking? | `§4.8.2` |
| Centered text over 2–3 lines? | `§4.7.1` |
| A headline face used at small size? | `§4.2.3` |

### "The colors look off / washed out / muddy"

| Check | Rule |
|---|---|
| **Saturation held constant across the ramp?** Ends will look grey | `§5.4` |
| Shades generated with `lighten()`/`darken()`? | `§5.3` |
| Yellow/orange/lime ramps going brown when darkened? | `§5.4.2` |
| Semi-transparent white over a colored surface? | `§2.3.a §6.1.2` |
| Two different grey families in one interface? | `§5.5.1` |
| Colors transcribed from an HSB picker without conversion? | `§5.1.1` |
| Only three greys, forcing improvised intermediates? | `§5.2.1` |

### "The layout feels wrong at some screen sizes"

| Check | Rule |
|---|---|
| Percentage widths on elements that shouldn't scale? | `§3.4.1` |
| An element wider at a smaller breakpoint than a larger one? | `§3.4.2` |
| Everything scaled proportionally instead of large-shrinks-faster? | `§3.5` |
| Mobile derived by collapsing desktop rather than designed? | `§3.3.1` |
| Flex children overflowing — missing `min-w-0`? | `§3.4.1` |
| Overlapping elements colliding at narrow widths? | `§6.5` |

### "Depth looks wrong"

| Check | Rule |
|---|---|
| Any shadow with a horizontal offset or negative Y? | `§6.1.1` |
| Inputs and wells reading as raised rather than inset? | `§6.1.3` |
| Raised elements with large soft shadows instead of tight sharp ones? | `§6.1.2` |
| A crisp contact shadow on a high-elevation element? | `§6.3.1` |
| A blurred shadow in an otherwise flat design? | `§6.4.2` |
| Dark UI relying on shadows, where they're invisible? | `§6.4.1` |

### "Images look bad"

| Check | Rule |
|---|---|
| Text legible over part of the image but not all of it? | `§7.2` |
| Small icons displayed at 3–4× their drawn size? | `§7.3.1` |
| Screenshots shrunk to illegibility? | `§7.3.2` |
| Favicon a shrunken full logo? | `§7.3.3` |
| User uploads at intrinsic aspect ratio? | `§7.4.1` |
| White-background uploads bleeding into the surface? | `§7.4.2` |
| Contrast lowered without brightness compensation? | `§7.2.3` |

---

## Part 3 — Overcorrections

Applying a rule too hard. Each is a real failure produced by a correct rule.

| Overcorrection | From over-applying | Correction |
|---|---|---|
| Everything squeezed into a narrow centered column | `§3.3` don't fill the screen | §3.3.3 — don't force it either. Tables need room |
| Secondary text so faint it's unreadable | `§2.5.3` labels are secondary | §2.5.4 — one step apart on spec content, not three |
| An interface gridded with dark hairlines | `§2.7.2` weight for contrast | Thicken **and keep the soft color**. Darkening was the thing being avoided |
| No borders anywhere, nothing separable | `§8.5` fewer borders | Fewer, not none. `§8.5.1–8.5.3` are alternatives, not prohibitions |
| Every heading tiny | `§2.6` titles are often labels | "Often small," not "always small." Rank drives it |
| Enormous white space on a data-dense tool | `§3.1` start with too much | §3.1.2 — density is legitimate when deliberate |
| Twenty-three color shades | `§5.3.5` trust your eyes | Tweaking existing shades is fine; **adding** is what breaks the system |
| Skipping semantic HTML because the default size is wrong | `§2.6` style independently of tag | Keep the tag, change the styling. `sr-only` if it should be invisible |
| Photorealistic bevels and gradients | `§6.1` emulate a light source | §6.1.4 — don't get carried away |

---

## Part 4 — False positives

Not findings. Reporting these costs credibility.

| Looks like a violation | Why it isn't |
|---|---|
| A dense dashboard | Deliberate density is legitimate — `§3.1.2` |
| `max-w-[70ch]` | Justified arbitrary value; `ch` states the measure rule literally — `§4.3` |
| A serif typeface | A personality decision, not an error — `§1.4.1` |
| No shadows anywhere | Flat design is valid; check depth is carried by color instead — `§6.4` |
| Centered hero headline | Centering is correct for short blocks — `§4.7.1` |
| A visually hidden heading | Correct application of `§2.6` |
| Different widths in one content column | Correct application of `§4.3.1` |
| A large red button in a confirmation dialog | Correct — destructive **is** primary there — `§2.8.1` |
| Asymmetric heading margins (`mt-12 mb-4`) | Correct application of `§3.6.a` |
| Two different background colors and no border | Correct application of `§8.5.2` |

---

## Cross-references

- Severity and reporting procedure → `13-audit-rubric.md`
- Full rule text → the chapter reference for that rule's number