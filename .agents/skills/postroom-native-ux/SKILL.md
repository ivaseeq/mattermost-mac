---
name: postroom-native-ux
description: Change or review Postroom Slint layout, keyboard interaction, focus restoration, or native accessibility.
---

# Slint and native interaction

- Follow the [Slint design](../../../slint-client/docs/slint-design.md) and [interaction decisions](../../../slint-client/docs/ux-decisions.md). Reuse established components and localized labels. Check the 640 px minimum and an ordinary width, light and dark appearance, and labels that can grow in translation.
- Trace keyboard and pointer entry, focus within the surface and return to the exact opener. Check Escape ordering when overlays are nested. Exercise the keyboard path with both editors present when the change affects the composer.
- Use component checks for layout and routing. Use the [native procedures](../../../slint-client/e2e/README.md) for the actual window, Accessibility (AX) focus and relevant assistive technology. Record dimensions and the observed focused element for layout or focus claims.
