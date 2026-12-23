# 09 — Behavior & Interaction Design (Framework-Agnostic)

> **UI has two equal pillars: Appearance (Look) and Behavior (Feel).**
> A visually polished screen with broken interaction logic (e.g., able to insert items but unable to delete them, dead-end dialogs, silent data loss) is a **P0/P1 usability defect**, never an acceptable delivery.

## Canonical Knowledge Anchors

Apply the mental models and invariants from these foundational works instead of inventing ad-hoc interaction rules:

- ***The Design of Everyday Things* (Don Norman)** — Affordances, signifiers, conceptual models, natural mapping, immediate feedback, and physical/logical constraints.
- ***About Face: The Essentials of Interaction Design* (Alan Cooper)** — Polite software, CRUD lifecycle symmetry, eliminating excise (unnecessary mechanical work), modeless feedback, and undo/forgiveness.
- ***Tiny Habits* / Fogg Behavior Model (BJ Fogg, `B = MAP`)** — Match interaction friction to action frequency and risk; place clear prompts at the exact moment of action.
- ***Don't Make Me Think* (Steve Krug)** — Self-evident navigation and controls that require zero deciphering.
- ***Jakob Nielsen's 10 Usability Heuristics*** — Especially Visibility of System Status (#1), User Control & Freedom (#3), Consistency & Standards (#4), and Error Prevention (#5).
- ***Designing Interfaces* (Jenifer Tidwell)** — Proven structural and behavioral interaction patterns.

---

## Core Behavioral Invariants (`§9.1`–`§9.6`)

### `§9.1` Lifecycle & CRUD Symmetry
Every user-manageable entity (presets, rules, entries, tags, profiles, filters, connections) MUST be audited across its full lifecycle: **Create / Read / Update / Delete / Toggle (Enable-Disable) / Reorder or Reset**.
- **No Insert-Only Traps**: If a user can create or insert an item, they MUST be able to edit and delete it—unless an explicit domain rule or code comment documents why the entity is append-only or immutable (e.g., audit logs).
- **Built-in vs. User-Created Distinction**: Protected built-in items may restrict deletion to "Disable" or "Reset to Default" (or offer "Duplicate / Save as Copy"), but user-created items MUST support clean deletion. Never force users to leave unwanted items disabled forever because a delete path was omitted.

### `§9.2` User Control, Reversibility & Zero Dead Ends
- **Clean Escape**: Every modal, drawer, popover, wizard, or inline edit mode MUST offer an obvious, lossless exit (`Cancel`, `Esc`, or outside click where safe) that restores prior state via an isolated draft—never mutating live state before confirmation.
- **Forgiveness & Destructive Safety**: Irreversible or high-impact destructive actions (deleting user data, resetting configuration, clearing lists) MUST provide either **Undo** (preferred for low-latency reversible actions) or a **clear confirmation** naming the exact object affected.
- **Zero State Traps**: No screen, step, or empty state may trap the user without a clear next action or way back.

### `§9.3` Visibility of System Status & Single-Channel Feedback
- **Perceptible Outcome**: Every user action MUST produce immediate, unambiguous feedback (in-place state change, loading indicator with preserved layout width, or single-channel status/toast on async completion). Never pair an inline validation/clamp alert with a duplicate same-copy toast; on runtime language (i18n) switch, immediately re-translate or clear active transient notices to prevent stale-locale text.
- **Single Source of Truth on Screen**: Any capacity, count, or status readout displayed across multiple regions on the same screen (e.g., preflight card, option list, summary total) MUST derive from one shared state source—never duplicated/hardcoded independently where values can contradict each other.
- **Dirty vs. Saved Clarity**: Make it unmistakable whether changes apply immediately (instant-apply) or require explicit saving (Save/Cancel bar with dirty indicator). Never silently discard unsaved edits on tab switch, dialog close, or navigation.

### `§9.4` Conceptual Model & Control Semantic Fidelity
- **One Control, One Honest Meaning**:
  - A **Switch / Toggle** only controls live binary on/off state—never side-effect navigation, modal deletion, or multi-choice cycling.
  - **Create** and **Edit** flows must clearly distinguish dialog title, initial values, and primary CTA verb.
  - **Keyboard & Focus Predictability**: `Enter` submits/confirms where expected, `Esc` cancels, and `Blur` behavior (auto-save vs. revert) stays consistent across the entire application.

### `§9.5` Error Prevention & Self-Healing Boundaries
- **Prevent Before Punishing**: Constrain invalid inputs early (inline validation, range bounds, duplicate checks) rather than letting users fill an entire form only to fail on submit.
- **Explain Disabled States**: When a primary or expected action is disabled, make the reason discoverable (helper text or tooltip)—never leave users guessing why a button is dead.
- **Resilient Edge Handling**: Empty strings, duplicate names, rapid double-clicks, validation rejections (e.g., invalid or unsafe input), and failed async requests must degrade gracefully with actionable recovery—always preserve raw user input intact on error re-renders for direct edit and retry, never resetting fields to default or initial values. Error/blocking screens expose **one** primary recovery action; secondary alternatives stay secondary/subtle.

### `§9.6` Friction Calibration (`B = MAP`)
- **Low Friction for Frequent Positive Flows**: Keep 80%-frequency actions 1–2 steps away with sensible defaults, inline editing, and keyboard shortcuts.
- **Deliberate Friction for Rare Destructive Flows**: Separate destructive triggers spatially and visually from primary positive actions; never place "Delete" or "Reset All" flush against "Save" or "Add" with identical prominence.

---

## Behavioral Audit Checklist

1. **CRUD Symmetry (`§9.1`)**: Can every user-created entity be created, viewed, edited, toggled (if applicable), and **deleted**? Are built-in vs. user items clearly differentiated?
2. **Reversibility & Escape (`§9.2`)**: Does `Cancel` / `Esc` roll back cleanly without mutating live state? Do destructive actions have Undo or explicit confirmation?
3. **Status & No Silent Loss (`§9.3`)**: Does every action give immediate feedback? Are unsaved changes protected from silent discard?
4. **Control Honesty (`§9.4`)**: Do all switches, buttons, inputs, and blur/enter/esc behaviors match user mental models consistently across sibling views?
5. **Error Prevention (`§9.5`)**: Are invalid/duplicate/empty inputs caught early with clear recovery, and are disabled controls explained?
6. **Friction Calibration (`§9.6`)**: Are high-frequency flows effortless while rare destructive actions are safely guarded and separated?