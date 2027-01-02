#![allow(clippy::unwrap_used)]

use sctoolbox_core::keybinding::Input;
use sctoolbox_keybindings::text::Names;

fn names(words: [&str; 15]) -> Names {
    let keys = [
        "leftMouse",
        "rightMouse",
        "middleMouse",
        "wheelUp",
        "wheelDown",
        "mouseButton",
        "mouseAxis",
        "button",
        "hat",
        "slider",
        "rotation",
        "axis",
        "dpad",
        "leftStick",
        "rightStick",
    ];
    let words: serde_json::Map<_, _> = keys.into_iter().zip(words).map(|(k, v)| (k.to_owned(), v.into())).collect();
    serde_json::from_value(words.into()).unwrap()
}

#[test]
fn inputs_are_called_what_the_page_calls_them() {
    let chinese = names([
        "鼠标左键",
        "鼠标右键",
        "鼠标中键",
        "滚轮上",
        "滚轮下",
        "鼠标按键 {number}",
        "鼠标 {axis} 轴",
        "按钮 {number}",
        "帽键{number} {direction}",
        "滑块 {number}",
        "{axis} 旋转",
        "{axis} 轴",
        "十字键",
        "左摇杆",
        "右摇杆",
    ]);
    let english = names([
        "Left mouse",
        "Right mouse",
        "Middle mouse",
        "Wheel up",
        "Wheel down",
        "Mouse button {number}",
        "Mouse {axis} axis",
        "Button {number}",
        "Hat{number} {direction}",
        "Slider {number}",
        "{axis} rotation",
        "{axis} axis",
        "D-pad",
        "Left stick",
        "Right stick",
    ]);
    let expected = [
        ("kb1_lalt+f", "LAlt + F", "LAlt + F"),
        ("kb1_rctrl+lshift+pgup", "RCtrl + LShift + PgUp", "RCtrl + LShift + PgUp"),
        ("kb1_np_1", "Num 1", "Num 1"),
        ("kb1_np_add", "Num +", "Num +"),
        ("kb1_escape", "Esc", "Esc"),
        ("kb1_up", "↑", "↑"),
        ("kb1_mouse1", "鼠标左键", "Left mouse"),
        ("mo1_mouse4", "鼠标按键 4", "Mouse button 4"),
        ("mo1_mwheel_down", "滚轮下", "Wheel down"),
        ("mo1_maxis_x", "鼠标 X 轴", "Mouse X axis"),
        ("js2_button3", "JS2 · 按钮 3", "JS2 · Button 3"),
        ("js1_hat1_up", "JS1 · 帽键1 ↑", "JS1 · Hat1 ↑"),
        ("js1_slider1", "JS1 · 滑块 1", "JS1 · Slider 1"),
        ("js1_rotz", "JS1 · Z 旋转", "JS1 · Z rotation"),
        ("js1_x", "JS1 · X 轴", "JS1 · X axis"),
        ("js1_lalt+button2", "JS1 · LAlt + 按钮 2", "JS1 · LAlt + Button 2"),
        ("gp1_shoulderl+a", "LB + A", "LB + A"),
        ("gp1_thumblx", "左摇杆 X", "Left stick X"),
        ("gp1_thumbr_up", "右摇杆 ↑", "Right stick ↑"),
        ("gp1_dpad_up", "十字键 ↑", "D-pad ↑"),
        ("gp1_triggerl_btn", "LT", "LT"),
        ("gp1_thumbl", "L3", "L3"),
    ];
    for (raw, in_chinese, in_english) in expected {
        let input = Input::parse(raw).unwrap();
        assert_eq!(chinese.input(&input, |_| None), in_chinese, "{raw}");
        assert_eq!(english.input(&input, |_| None), in_english, "{raw}");
    }

    let button = Input::parse("js2_button3").unwrap();
    assert_eq!(english.input(&button, |n| Some(format!("JS{n} Left"))), "JS2 Left · Button 3");
    assert_eq!(english.input(&button, |_| Some("  ".into())), "JS2 · Button 3");
}
