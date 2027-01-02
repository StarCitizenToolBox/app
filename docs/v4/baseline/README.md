# v3 界面基准图

旧版 Flutter 界面填充 `demo/` 演示数据后的截图（1280×810），作为 v4 的视觉对照。

```bash
nix develop                                            # Flutter 开发环境
flutter test test/baseline/baseline_shots.dart         # 全部 27 张，约 20 秒
flutter test test/baseline/baseline_shots.dart --plain-name p4k_browse
git checkout pubspec.lock                              # flutter 会改写它
```

v4 用同一份演示数据截图：

```bash
cargo run -p sctoolbox -- --snap home.png --scene home --settle --scale 1 --size 1280x810
```

看图时注意，以下是 v3 或测试环境本身的问题，v4 不需要照搬：

- `home.png` 服务器状态一行在中文下溢出 14 像素（黄黑条纹），v3 正式版也如此。
- `p4k_browse_text.png`、`dcb_*.png` 里代码编辑区的文字是方块：编辑器没有指定字体，测试环境只有占位字体。
- `tools.png` 里除 P4K / DCB 查看器以外的功能，以及导航、诊断、性能优化、按键绑定，在 v4 中由插件提供。
