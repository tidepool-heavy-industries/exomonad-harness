# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Users

The primary user works with an agent as a daily companion. The conversation must
remain comfortable to read and write in on desktop, at narrow widths, and at
browser zoom.

## Product Purpose

The GUI supports sustained conversations with agents. Users read streaming
answers and inline notebook cells, respond to forms in context, and steer agents
without losing their place.

## Operating Context

An embedded session opens the main conversation when the current root is
unambiguous. Exact worker links keep their original target. The compact header
holds worker switching, tree, timeline, inbox, and recovery. Synthetic browser
fixtures support frontend iteration independently of live engine qualification.

## Capabilities and Constraints

Notebook source and retained results appear in the conversation. Diagnostic
metadata remains accessible through disclosure. Preserve drafts, selection,
reading position, keyboard access, deliberate focus, and readable submitted
responses.

Execution labels must reflect observed evidence: retained output does not by
itself establish successful execution. Missing telemetry is a separate engine
or coordinator dependency, not something the GUI may invent.

## Brand Commitments

Use Live Patina — High Current, selected by the operator after reviewing the
[GUI style bible](docs/gui-style-bible.md). Petrol surfaces, verdigris actions,
warm ivory reading text, and restrained brass attention cues now define the
implemented palette; Solarized and Catppuccin are historical comparisons. The
existing font choices remain, with 16px chat prose and 14px plain-source code.
IBM Plex Mono regular and semibold are now self-hosted, so code does not rely on
the operator’s installed fonts. Root
[DESIGN.md](DESIGN.md) records actual tokens; the bible also contains aspirations
that are not implemented. The existing chat brief in docs/gui-usability-brief.md
takes precedence over the older non-chatbot direction in docs/web.md.

## Evidence on Hand

The production GUI and synthetic browser fixtures are recorded at commit
715e111221f8841cb7ac3a95c27ce7b66f1ff89c. Existing screenshots include desktop,
narrow layouts, 200% zoom, forms, code, failures, and recovery. The implementation
ownership guide is docs/gui-structure.md.

## Product Principles

- Make the ongoing conversation understandable while execution continues.
- Keep required responses discoverable and attached to their context.
- Preserve user control of reading, drafting, and focus.
- Communicate only states supported by evidence.
- Keep technical depth available without making it dominate routine use.
