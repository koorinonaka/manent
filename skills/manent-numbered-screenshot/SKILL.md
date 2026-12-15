---
name: manent-numbered-screenshot
description: Make numbered screenshots for how-to guides and bug reports with Manent's MCP tools - capture a window, put numbered badges and boxes on its UI elements, check the result, and save a PNG. Use when the user asks for a screenshot with steps, numbers, callouts or highlights, such as "show how to change X with a numbered screenshot" or "screenshot this bug with the buttons marked".
---

# Numbered screenshots with Manent

Manent is a Windows screen-capture tool. Its built-in MCP server (`manent`) captures a window
as a pin, draws annotations on the pin, and saves it as a PNG. This skill turns that into
step-numbered screenshots.

Coordinates:

- `list_elements` and `capture` use physical screen pixels: `[x, y, width, height]`.
- `annotate` uses pixels of the full-size pin image, with the origin at its top-left corner.
  The PNG it returns may be scaled down: multiply what you measure on the PNG by
  `pin_width / width`.
- Prefer `element` over coordinates. Guessing a position from the image is often tens of
  pixels off.

## Steps

1. **Check that Manent answers.** Call `list_elements` with no arguments. If the `manent`
   tools are missing or the call fails, ask the user to start Manent and turn on
   Settings > General > "Use from AI agents (MCP)", then register it once:
   `claude mcp add --transport http manent http://127.0.0.1:47825/mcp`.
2. **Find the window and its elements.** Pick the window from the list by title or class.
   Call `list_elements` again with its `window` to get element ids. If the screen the user
   wants is not open yet (a dialog, a settings page), ask the user to open it, or say which
   step is missing, then list again. Element ids are valid only until the next
   `list_elements` with a window.
3. **Capture.** Call `capture` with the `window` (or one `element` for a part of it).
   If `overlapped_by` is not empty, another window covers it: call `close_pin` on the pin,
   ask the user to bring the window to the front, and capture again.
4. **Annotate in step order.** One `annotate` call can carry all the marks:
   - a `badge` per step with `element` (it sits on the element's top-left corner; add
     `"anchor": "center"` to put it in the middle);
   - a `rect` around the element to press, with the same `element`;
   - `text` for a short note, `arrow` from the note to the target;
   - a `mosaic` over personal data (names, e-mail addresses, tokens) that shows in the
     capture.

   Badges without `number` count 1, 2, 3... on each pin. For a second screenshot of the
   same guide, give the first badge `number` to continue (4, 5...).
5. **Look at the returned image.** Check every badge and box is on the right element and
   nothing private is readable. To fix, call `annotate` again with `"replace": true` and
   the full corrected list. It removes the pin's annotations and draws the new ones as
   one step.
6. **Save and clean up.** Call `save` with a plain `name` (no folders), such as
   `step-1-open-settings`. It returns the full path in the folder set in Manent's
   settings. It never overwrites a file. Copy the file to where the user wants it, then
   call `close_pin`.

## Example

```json
{ "name": "annotate", "arguments": {
  "pin": 1,
  "annotations": [
    { "type": "badge", "element": 12 },
    { "type": "rect", "element": 12 },
    { "type": "badge", "element": 31 },
    { "type": "rect", "element": 31 },
    { "type": "mosaic", "element": 40 }
  ]
} }
```

## Rules

- Only pins made by `capture` can be annotated, saved or closed. The user's own pins are
  not touched.
- A pin the user is editing (annotation mode is on) refuses `annotate`. Ask the user to
  press Done on its toolbar.
- `ink`, `width`, `size` and `deco` take only the values in the tool's schema. Omitted
  values use Manent's current toolbar defaults.
- Do not leave pins open: close each pin after saving it, or when you abandon it.
