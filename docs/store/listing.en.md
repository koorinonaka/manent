# Microsoft Store listing (English)

Text to paste into the English (en-us) Store listing in Partner Center. It follows the structure of `listing.ja.md`. The English feature copy and meta description in `site/index.html` use the same wording.

## Product name

Manent

## Short description

A pinning screen capture tool for Windows 11. Your capture stays on screen where you took it, at actual size, instead of becoming a file. Lay it over what is underneath, draw on it, or record a GIF that pins the same way.

## Description

Manent is a pinning screen capture tool: your capture stays where you took it. It does not become a file. It stays on screen as a pin, at actual size. You can draw on a pin, and a recorded GIF becomes a pin too.

PINS
• Drag to move a pin, and scroll to zoom
• Lower the opacity to lay it over what is underneath
• Pass clicks to the window below to work in the app behind the pin
• Pins keep their captured size even when monitors use different scaling

CAPTURE
• Capture with the hotkeys or by clicking the tray icon
• Choose Manent as the default app in Windows, and Win+Shift+S captures with Manent too
• Hold Ctrl, and the window or control under the cursor lights up. Click to capture exactly that
• The screen freezes the moment you press the still-capture key, so menus and tooltips stay put
• Right-click an image in File Explorer and choose "Pin with Manent" to pin the image file

ANNOTATE
• Nine tools: arrow, line, rectangle, ellipse, text, number badge, pen, highlighter and mosaic
• Select and move any mark later, or undo it

GIF
• Record a region, and a GIF pin appears where you stopped
• Trim both ends in the film strip and delete the frames you do not need
• Press Ctrl+C to copy it as a GIF file

COPY AND SAVE
• Copy a still, a GIF or the current GIF frame
• Save as PNG or GIF
• Scale a GIF down from 100% to 25%, and set a size limit from 25 MB down to 1 MB. When a GIF is over the limit, Manent shrinks it until it fits

MORE
• The display language (Japanese or English) and the theme (light or dark) follow your Windows settings
• Manent collects no personal information. The Store version makes no network connections, and the Store handles its updates

The name comes from the Latin saying Verba volant, scripta manent: spoken words fly away, written ones remain.

## Product features (one per line)

- Pins that stay where you took them, at actual size
- Lower a pin's opacity to overlay what is underneath
- Pass clicks through to work in the app behind a pin
- Hold Ctrl to pick a window or control to capture
- Freeze the screen to capture menus and tooltips
- Nine annotation tools, including arrows, number badges and mosaic
- Recorded GIFs become pins too
- Trim a GIF and delete frames in the film strip
- Pin an image file from the File Explorer context menu
- Save as PNG or GIF

## Search terms (up to 7)

1. screenshot
2. screen capture
3. pin
4. screen recorder
5. GIF
6. annotate
7. snipping

## Screenshots

Upload the five images in `docs/store/screenshots/en/` (1440×810 each) in this order. They are captured by `.agents/tasks/evidence/direct-20261115-store-screenshots/shots.ps1 -Lang en`.

The backdrop is only Windows' own Notepad and Photos. Photos shows the author's own photo (cropped to landscape, metadata removed).
Every image is a plain crop of the real screen, not scaled or composited.
The earlier set, shot over a made-up web app, failed policy 10.1.1.3 (not direct captures from the product) on 2026-11-15.
The reviews before and after the shoot are `review-before.md` and `review-after.md` in the evidence folder.
Photos' own labels are Japanese because the capture PC runs Windows in Japanese.

1. `1-gif-pin.png`: a GIF pin of zooming and panning the photo in Photos, with the film strip
2. `2-annotate.png`: a pin taken from Notepad, laid over the photo, with a box, an arrow, numbers and a highlighter drawn on it
3. `3-pin-opacity.png`: a pin taken from the photo, moved over Notepad and set to 60% opacity
4. `4-ctrl-highlight.png`: a Photos control (the zoom-out button) lit up while holding Ctrl
5. `5-settings.png`: the Settings window (Recording and Hotkeys). The update rows, which the Store build hides, are not shown.

## Other fields

- Privacy policy URL: https://koorinonaka.github.io/manent/privacy.html
- Website: https://koorinonaka.github.io/manent/
- Store page: https://apps.microsoft.com/detail/9MZS4ZX9KT60 (product ID `9MZS4ZX9KT60`)
- Support contact: https://github.com/koorinonaka/manent/issues
- Copyright and trademark info: © 2026 koorinonaka
