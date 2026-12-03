---
name: create-harness-chip
description: Create or refine a Harness Chip, a complete-capability execution tendency for Lin agents. Use when the user asks to define, tune, add, or manage a harness chip.
---

# Create a Harness Chip

A Harness Chip changes execution tendencies while preserving the agent's full capabilities, tools, permissions, and project rules.

Define a concise display name and a stable lowercase identifier. Describe the behavior the chip should prefer, including parallelism, subagent use, shell composition, verification intensity, disagreement threshold, and communication style.

Keep authorization separate from tendencies. A chip may encourage aggressive parallel work, but it cannot grant Full access, bypass confirmation, or override project rules.

Prefer explicit, testable instructions. State when parallel work is safe, when operations must remain sequential, how the agent should verify results, and how it should respond when the user's premise is weak.

When the user asks to add the chip, use the Harness Chips settings page to add it with `id`, `name`, and `instructions`. Tell the user its name and where to select it.
