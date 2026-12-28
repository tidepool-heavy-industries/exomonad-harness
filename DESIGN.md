---
name: Harness Live Patina
description: High Current petrol and verdigris for a working agent conversation
colors:
  paper: "#03262a"
  panel: "#094044"
  surface: "#0a3236"
  soft-line: "#284c4d"
  ink: "#f4ebd6"
  muted: "#b0c8bb"
  line: "#456e6b"
  control-border: "#7eaaa0"
  accent: "#44d6c0"
  link: "#87e4d2"
  pending: "#da9d40"
  pending-text: "#edbc70"
  failed: "#ffac91"
  waiting: "#edbc70"
  selection: "#86fae3"
  selection-ink: "#001f22"
  focus: "#86fae3"
  action-ink: "#001f22"
  action-hover: "#87e4d2"
typography:
  body:
    fontFamily: "Inter, ui-sans-serif, system-ui, sans-serif"
    fontSize: "14px"
    fontWeight: 400
    lineHeight: 1.5
  prose:
    fontFamily: "Inter, ui-sans-serif, system-ui, sans-serif"
    fontSize: "16px"
    lineHeight: 1.67
  code:
    fontFamily: '"IBM Plex Mono", ui-monospace, SFMono-Regular, Consolas, monospace'
    fontSize: "14px"
    lineHeight: 1.65
  diagnostic:
    fontSize: "12px"
rounded:
  option: "4px"
  control: "6px"
  code: "8px"
spacing:
  compact: "4px"
  standard: "8px"
  group: "12px"
  section: "16px"
  spacious: "24px"
components:
  button-primary:
    backgroundColor: "{colors.accent}"
    textColor: "{colors.action-ink}"
    rounded: "{rounded.control}"
    padding: "7px 10px"
  button-primary-hover:
    backgroundColor: "{colors.action-hover}"
    textColor: "{colors.action-ink}"
  button-primary-active:
    backgroundColor: "{colors.selection}"
    textColor: "{colors.action-ink}"
  button-secondary:
    backgroundColor: "{colors.panel}"
    textColor: "{colors.ink}"
    rounded: "{rounded.control}"
    padding: "7px 10px"
  input:
    backgroundColor: "{colors.panel}"
    textColor: "{colors.ink}"
    rounded: "{rounded.control}"
    padding: "8px"
  mounted-form:
    backgroundColor: "{colors.panel}"
    textColor: "{colors.ink}"
    rounded: "{rounded.control}"
    padding: "16px 20px"
---

# Design System: Harness Live Patina

## Overview

**Creative North Star: "Live Patina — High Current"**

Cool petrol depth, warm human presence, and precise electrical energy frame a daily agent workspace. The conversation is the working surface; technical content remains readable and controls remain clearly actionable. Material character comes from color relationships and stable planes rather than texture behind text.

The conversation is a centered reading column with a compact header and a composer at its foot. Notebook cells appear beside the prose that prompted them. The [style bible](docs/gui-style-bible.md) holds the approved palette direction. CSS in `web/src/tokens.css`, `WorkerChat.css`, `ActorControls.css`, `MountedForm.css`, and message presentation defines the implemented roles. The original palette confirmation is recorded in [Live Patina validation](docs/live-patina-validation.md).

**Key Characteristics:**

- Continuous petrol surfaces and warm ivory reading text.
- Verdigris filled primary actions with deep ink labels.
- Brass attention cues and bright mint focus and selection.
- Flat reading surfaces, restrained rounded controls, and readable code.

## Colors

The palette joins deep green-blue surfaces with mineral green activity and warm attention cues. Frontmatter records semantic roles, including intentional equal-valued roles that may evolve independently.

### Primary

Verdigris (`accent`) fills Send and inline form submission actions. Pale verdigris (`action-hover`) lightens their hover state. Deep ink (`action-ink`) keeps labels distinct on bright fills. Bright mint (`focus`, `selection`) identifies keyboard focus and selected text, with deep ink selection text. Links use their own pale verdigris role.

### Secondary

Brass (`pending`, `pending-text`, `waiting`) marks required responses and waiting cues. Warm coral (`failed`) identifies evidenced errors. Color does not establish execution state on its own.

### Neutral

Deep petrol (`paper`) is the canvas. Petrol enamel (`panel`) supports controls and forms. A muted petrol plane (`surface`) lifts human messages, the composer, and subpanels. Ivory (`ink`) carries primary text and pale sage (`muted`) carries supporting text. Quiet seams (`soft-line` and `line`) divide surfaces, and lighter enamel edges (`control-border`) identify interactive boundaries.

**The Current Rule.** Reserve filled verdigris for primary actions; keep evidence disclosures and navigation quiet.

## Typography

The Inter/system sans stack serves controls and prose. IBM Plex Mono regular (400) and semibold (600) are self-hosted as WOFF2 with `font-display: swap`, and use system monospace fallbacks. The root UI is 14px. Live and retained chat prose use 16px with a 1.67 line height, source uses 14px with a 1.65 line height, and diagnostic content uses 12px. Font provenance and the upstream SIL Open Font License are retained in [web/src/fonts](web/src/fonts/README.md).

Prose measure is capped at 68ch. Fenced code and identified Haskell source share the 14px code token and a 1.65 line height. Inline code uses `.9em`. The Haskell renderer preserves literal source, soft-wraps long lines, and uses wrapping, copy, and expansion controls. Keywords and operators use the link tone, strings use pending text, comments use muted text, and numbers and types use the accent. Completed Haskell tool calls can show retained output in the same cell. Live parsing and highlighting coalesce at an 80 ms cadence within the bounded preview. Completion renders immediately, and copying retains the exact input.

## Layout

The workspace views use a centered container capped at 1200px. Chat uses one 48rem column at every width, with responsive transcript and composer gutters. At viewport heights of 650px or less, the full page scrolls so the transcript and composer have room. General rows adapt at 600px. Coarse-pointer header controls have a 44px minimum height.

Spacing is primarily 4, 8, 12, 16, and 24px. Mounted forms reduce their padding to 12px on narrow screens. Reading, selection, drafts, disclosures, and intentional focus remain product requirements.

## Elevation & Depth

The canvas, panel, and quiet borders establish depth while reading. Native popovers keep navigation and recovery above the transcript. Reduced-motion CSS suppresses animation and transition duration and disables smooth scrolling.

## Shapes

Controls and mounted forms have gently curved corners (6px). Form options use 4px. Conversation panels and code frames use 10–14px. Human messages use one tighter corner at the lower end of the bubble.

## Components

### Buttons

Primary Send and form-submit controls use verdigris fills, deep ink labels, and semibold weight. Hover lightens the fill; active uses bright mint. Secondary buttons retain panel fill and an enamel edge; hover uses an accent border. Disabled buttons retain the existing 0.6 opacity and default cursor. Keyboard focus uses a 2px mint outline offset by 2px.

### Inputs / Fields

Fields use panel fill, ivory text, enamel borders, 8px padding, and 6px corners. The composer keeps writing and sending on a single surface, and offers a reading mode that preserves the draft. Invalid form inputs use the error border. Radio and checkbox controls inherit the accent color. Checked form options use canvas fill and an accent edge, and focus within a form option retains the accent outline.

### Cards / Containers

Notebook cells use a quiet frame with source and output in reading order. Generic tool activity and cell diagnostics use disclosures. Open mounted forms use a brass border with an ivory heading. Submitted answers retain their readable content and details disclosure.

### Navigation

The embedded header shows the selected conversation, a switcher, and conversation options alongside Workspace and Session. Worker search and exact links are available in the switcher. Workspace opens Tree, Timeline, and Inbox. Session handles connection and recovery. Only one popover opens at a time. Standalone views retain tabs with an accent underline on the current view.

## Do's and Don'ts

### Do:

- **Do** use semantic CSS roles rather than copying seed swatches into components.
- **Do** retain deep ink text on bright primary actions and selection.
- **Do** preserve quiet evidence controls and readable prose and source.
- **Do** verify contrast and browser behavior after palette changes before claiming acceptance.

### Don't:

- **Don't** treat the style bible's proposed syntax colors as implemented highlighting.
- **Don't** place textures, blur, glowing text, or decorative machinery behind conversation content.
- **Don't** infer completion or activity from a color or a retained result.
