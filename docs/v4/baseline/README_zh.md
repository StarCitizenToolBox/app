# v3 界面基准图

[English](README.md) | 中文

Flutter 版各页面填充 `demo/` 演示数据后的截图（1280×810），用于与 v4 对照。制作截图的代码不在主分支。

v4 的相同页面：

```bash
cargo run -p sctoolbox -- --snap home.png --scene home --settle --scale 1 --size 1280x810
```

v4 无需照搬：

- `home.png`：服务器状态在中文下溢出 14 像素（黄黑条纹），为 v3 的缺陷。
- `p4k_browse_text.png`、`dcb_*.png`：代码编辑区的文字显示为方块，因为测试环境只有占位字体。
- `tools.png`：v4 中由插件提供这些功能，以及导航、诊断、性能优化和按键绑定。
