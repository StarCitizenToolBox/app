# Baseline pictures of v3

English | [中文](README_zh.md)

Pages of the Flutter app with the demo data of `demo/` (1280×810), for comparison with v4. The code that made them is not in the main branch.

The same page in v4:

```bash
cargo run -p sctoolbox -- --snap home.png --scene home --settle --scale 1 --size 1280x810
```

Not to be reproduced in v4:

- `home.png`: the server status overflows by 14 pixels in Chinese (yellow and black stripes), a fault of v3.
- `p4k_browse_text.png`, `dcb_*.png`: text in the code editor appears as boxes because the test environment has only a placeholder font.
- `tools.png`: in v4, plugins provide these features, as well as navigation, diagnosis, performance and keybindings.
