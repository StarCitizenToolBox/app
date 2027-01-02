//! The page's engine: components, hooks, what goes to the app, and styles.

use sctoolbox_plugins::manifest::View;
use sctoolbox_plugins::modules::Modules;
use sctoolbox_plugins::package::Package;
use sctoolbox_plugins::testing::Page;
use sctoolbox_plugins::tree::{MAX_NODES, Node};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// What `<T a={1}>..</T>` is compiled to, and short names.
const JSX: &str = "
const h = (t, p, ...c) => typeof t === 'string' ? { t, p: p || {}, c, k: p?.key } : { t, p: c.length ? { ...p, children: c } : { ...p }, c: [], k: p?.key };
const { useState, useRef, useMemo, useCallback, useEffect, useSize, memo, Fragment } = sct.ui;
const log = (...all) => console.log(...all);
";

fn open(script: &str) -> Page {
    let manifest = json!({
        "id": "test", "version": "1.0.0", "api": "1.0", "icon": "puzzle", "main": "main.js", "author": "test",
        "name": { "en": "Test" }, "description": { "en": "Test" },
    });
    let script = format!("(() => {{ {JSX} {script} }})()");
    Page::script(&script, manifest, &Modules::default()).expect("the script runs")
}

/// A page of components: `App` is in the script.
fn app(script: &str) -> Page {
    open(&format!("{script}; return App;"))
}

fn lines(page: &Page, word: &str) -> usize {
    page.session.log().iter().filter(|line| line.contains(word)).count()
}

fn settle() {
    std::thread::sleep(Duration::from_millis(120));
}

/// The app's own pictures are of this page: what changes in the components has to
/// change there as well.
#[test]
fn the_page_of_the_demo_opens() {
    let page = open(&format!("{}; return __plugin.default;", include_str!("../../../demo/plugins/gallery.js")));
    page.wait_text("tone: caution").unwrap();
    page.press("primary").unwrap();
    page.wait_text("\"OK\"").unwrap();
}

#[test]
fn only_what_changed_is_made_again() {
    let page = app("
        const Count = () => { const [n, set] = useState(0); log('count drawn'); return h('button', { label: 'more', value: String(n), onPress: () => set(n + 1) }) };
        const Still = () => { log('still drawn'); return h('view', {}, h('text', { value: 'still' })) };
        const App = () => h('view', {}, h(Still), h(Count))");
    let before = page.wait_text("\"0\"").unwrap();
    page.press("more").unwrap();
    page.press("more").unwrap();
    let after = page.wait_text("\"2\"").unwrap();
    // The very same node, not an equal one.
    assert!(Arc::ptr_eq(&before.children[0], &after.children[0]));
    assert_eq!(before.children[1].id, after.children[1].id);
    assert_eq!((lines(&page, "still drawn"), lines(&page, "count drawn")), (1, 3));
}

#[test]
fn keys_keep_state_when_the_order_changes() {
    let page = app("
        const Row = ({ name }) => { const [n, set] = useState(0); return h('button', { label: name, value: name + n, onPress: () => set((n) => n + 1) }) };
        const App = () => {
          const [names, set] = useState(['a', 'b', 'c']);
          return h('view', {}, h('button', { label: 'turn', onPress: () => set([...names].reverse().filter((name) => name !== 'b')) }), names.map((name) => h(Row, { key: name, name })));
        }");
    let before = page.wait_text("a0").unwrap();
    page.press("a").unwrap();
    page.wait_text("a1").unwrap();
    page.press("turn").unwrap();
    let after = page.wait(|node| node.children.len() == 3).unwrap();
    let values: Vec<_> = after.children[1..].iter().map(|node| node.text("value")).collect();
    assert_eq!(values, ["c0", "a1"]);
    assert_eq!(after.children[1].id, before.children[3].id);
}

#[test]
fn effects_run_after_the_page_and_are_cleaned_up() {
    let page = app("
        const Part = ({ n }) => { useEffect(() => { log('begin ' + n); return () => log('end ' + n) }, [n]); useEffect(() => log('each'), undefined); return h('text', { value: 'n' + n }) };
        const App = () => { const [n, set] = useState(1); return h('view', {}, h('button', { label: 'next', onPress: () => set(n + 1) }), h('button', { label: 'same', onPress: () => set((n) => n) }), n < 3 && h(Part, { n })) }");
    page.wait_text("n1").unwrap();
    page.press("next").unwrap();
    page.wait_text("n2").unwrap();
    page.press("same").unwrap();
    page.press("next").unwrap();
    page.wait(|node| node.children.len() == 2).unwrap();
    settle();
    let log: Vec<_> = page.session.log().into_iter().filter(|line| !line.contains("each")).collect();
    let said = |i: usize, text: &str| assert!(log.get(i).is_some_and(|line| line.ends_with(text)), "{log:?}");
    ["begin 1", "end 1", "begin 2", "end 2"].iter().enumerate().for_each(|(i, text)| said(i, text));
    assert_eq!((log.len(), lines(&page, "each")), (4, 2));
}

#[test]
fn what_an_effect_sets_is_on_the_same_page() {
    let page = app("
        const App = () => { const [n, set] = useState(0); useEffect(() => { if (n < 5) set(n + 1) }, [n]); return h('text', { value: 'n' + n }) }");
    assert_eq!(page.wait(|_| true).unwrap().text("value"), "n5");
    let endless =
        app("const App = () => { const [n, set] = useState(0); set(n + 1); return h('text', { value: 'n' + n }) }");
    endless.wait_text("again and again").unwrap();
}

#[test]
fn refs_and_memos() {
    let page = app("
        const App = () => {
          const [list, set] = useState([]);
          const send = useCallback((n) => set((list) => [...list, n]), []);
          const drawn = useRef(0); drawn.current++;
          const sum = useMemo(() => { log('summed'); return list.reduce((a, b) => a + b, 0) }, [list]);
          const [, again] = useState(0);
          const first = useRef(send);
          return h('view', {}, h('button', { label: 'add', onPress: () => { send(2); send(3) } }), h('button', { label: 'again', onPress: () => again((n) => n + 1) }),
            h('text', { value: `sum ${sum} drawn ${drawn.current} same ${first.current === send}` }));
        }");
    page.wait_text("sum 0 drawn 1 same true").unwrap();
    page.press("add").unwrap();
    page.wait_text("sum 5 drawn 2 same true").unwrap();
    page.press("again").unwrap();
    page.wait_text("sum 5 drawn 3").unwrap();
    assert_eq!(lines(&page, "summed"), 2);
}

#[test]
fn a_broken_component_leaves_the_rest_alone() {
    let page = app("
        const Bad = ({ on }) => { const [n] = useState(7); if (on) throw new Error('oh no'); return h('text', { value: 'well ' + n }) };
        const Odd = ({ on }) => on ? { nothing: 1 } : h('text', { value: 'fine' });
        const App = () => { const [on, set] = useState(false); return h('view', {}, h('button', { label: 'switch', onPress: () => set(!on) }), h(Bad, { on }), h(Odd, { on }), h('text', { value: 'rest' })) }");
    page.wait_text("well 7").unwrap();
    for _ in 0..3 {
        page.press("switch").unwrap();
        let broken = page.wait_text("oh no").unwrap();
        assert!(broken.outline().contains("rest") && broken.outline().contains("that is no component"));
        page.press("switch").unwrap();
        let well = page.wait_text("well 7").unwrap();
        assert!(well.outline().contains("fine") && !well.outline().contains("oh no"));
    }
    assert!(page.session.log().iter().any(|line| line.contains("in App › Bad")), "{:?}", page.session.log());
}

#[test]
fn hooks_out_of_order_are_named() {
    let page = app("
        const Odd = ({ on }) => { if (on) useState(1); const [n] = useState(2); return h('text', { value: 'n' + n }) };
        const App = () => { const [on, set] = useState(false); return h('view', {}, h('button', { label: 'switch', onPress: () => set(true) }), h(Odd, { on })) }");
    page.wait_text("n2").unwrap();
    page.press("switch").unwrap();
    page.wait_text("same order every time").unwrap();
}

#[test]
fn fragments_and_plain_components_mix() {
    let page = app("
        const Pair = ({ children }) => h(Fragment, {}, h('text', { value: 'before' }), children, h('text', { value: 'after' }));
        const App = () => h('view', {}, h(Pair, {}, 'inside', 3, null, false, [h('button', { label: 'old', onPress() {} })]))");
    let node = page.wait(|_| true).unwrap();
    let kinds: Vec<_> = node.children.iter().map(|child| (child.kind.as_str(), child.text("value"))).collect();
    assert_eq!(kinds, [("text", "before"), ("text", "inside"), ("text", "3"), ("button", ""), ("text", "after")]);
}

#[test]
fn a_page_knows_its_room() {
    let page = app(
        "const App = () => { const { width, height } = useSize(); return h('text', { value: `${width} by ${height}` }) }",
    );
    let [width, height] = View::default().size();
    page.wait_text(&format!("{width} by {height}")).unwrap();
    page.session.resize(1200.4, 800.0);
    page.wait_text("1200 by 800").unwrap();
}

#[test]
fn lists_make_only_rows_in_sight() {
    let page = app("
        const Row = memo(({ i }) => { log('row'); return h('text', { value: 'row ' + i }) });
        const App = () => h('list', { key: 'l', count: 10000, rowHeight: 20, row: (i) => h(Row, { i }) })");
    let node = page.wait(|_| true).unwrap();
    assert_eq!((node.children.len(), lines(&page, "row")), (36, 36));
    page.session.rows("l", 20, 44);
    let node = page.wait(|node| node.number("first") == Some(8.0)).unwrap();
    assert_eq!((node.children.len(), node.children[0].text("value")), (48, "row 8"));
    // Those that were there are kept.
    assert_eq!(lines(&page, "row"), 56);
}

#[test]
fn handlers_stay_and_see_the_latest_values() {
    let page = app(
        "const App = () => { const [n, set] = useState(0); return h('button', { label: 'b', value: 'v' + n, onPress: () => set(n + 1) }) }",
    );
    let number = page.wait_text("v0").unwrap().handler("onPress").unwrap();
    for n in 1..6 {
        page.session.press(number, vec![], true);
        let node = page.wait_text(&format!("v{n}")).unwrap();
        assert_eq!(node.handler("onPress"), Some(number));
    }
}

#[test]
fn movements_are_put_together() {
    let page = app("const App = () => { const seen = useRef([]); const [n, set] = useState(0);
        return h('view', { onPointerMove: (e) => { seen.current.push(e.x); set(e.x) } }, h('text', { value: `at ${n}` }), h('text', { value: `times ${seen.current.length}` })) }");
    let handler = page.wait_text("at 0").unwrap().handler("onPointerMove").unwrap();
    for x in 1..=500 {
        page.session.happened(handler, json!({ "type": "pointermove", "x": x }));
    }
    let node = page.wait_text("at 500").unwrap();
    let times: usize = node.children[1].text("value")["times ".len()..].parse().unwrap();
    assert!(times < 60, "{times}");
}

#[test]
fn wrong_styles_are_named_once_and_left_out() {
    let page = app("
        const Card = ({ i }) => h('view', { key: 'card', style: { paddin: 4, width: 'wide', gap: 1e99, opacity: 3, blur: 900, color: '$pink', hover: { bakground: '#fff' }, boxShadow: Array(9).fill({}) } });
        const App = () => h('view', {}, [1, 2, 3].map((i) => h('view', { key: i }, h(Card, { i }))))");
    let node = page.wait(|_| true).unwrap();
    let style = node.find(&|node| node.text("key") == "card").unwrap().style.clone().unwrap();
    assert_eq!((style.opacity, style.blur, style.width, style.gap), (Some(1.0), Some(64.0), None, None));
    settle();
    let log = page.session.log();
    for part in [
        "\"paddin\"; \"padding\" was meant?",
        "width: ",
        "gap: ",
        "color: \"pink\"",
        "hover: there is no style \"bakground\"",
        "6 shadows",
    ] {
        assert_eq!(log.iter().filter(|line| line.contains(part)).count(), 1, "{part}: {log:#?}");
    }
    assert!(log.iter().all(|line| line.starts_with("Card › <view \"card\">")), "{log:#?}");
}

#[test]
fn a_page_has_limits() {
    let many = app(
        "const App = () => { const [n, set] = useState(3); return h('view', {}, h('button', { label: 'many', onPress: () => set(n > 3 ? 3 : 20000) }), Array.from({ length: n }, (_, i) => h('view', { key: i }))) }",
    );
    many.wait(|node| node.children.len() == 4).unwrap();
    let handler = many.session.page().unwrap().children[0].handler("onPress").unwrap();
    many.session.press(handler, vec![], true);
    many.wait_text(&format!("more than {MAX_NODES}")).unwrap();
    // And it comes back.
    many.session.press(handler, vec![], true);
    many.wait(|node| node.children.len() == 4).unwrap();

    let deep = app(
        "const Deep = ({ n }) => h('view', {}, n ? h(Deep, { n: n - 1 }) : 'end'); const App = () => h(Deep, { n: 90 })",
    );
    deep.wait_text("nested deeper").unwrap();
    let endless = app("const App = () => h('view', {}, h(App))");
    endless.wait(|_| true).unwrap();
    assert!(endless.session.log().iter().any(|line| line.contains("nested without end")));

    let blurs = app(
        "const App = () => h('view', {}, Array.from({ length: 50 }, (_, i) => h('view', { key: i, style: { blur: 4, loop: { opacity: [0, 1] } } })))",
    );
    let node = blurs.wait(|node| node.children.len() == 50).unwrap();
    let blurred = |node: &Node| node.style.as_ref().is_some_and(|style| style.blur.is_some());
    assert_eq!(node.children.iter().filter(|child| blurred(child)).count(), 24);
}

#[test]
fn the_web_parts_that_are_there() {
    let page = app("
        const App = () => {
          const [lines, set] = useState([]);
          useEffect(() => { (async () => {
            const out = [];
            const check = (name, fine) => { if (!fine) out.push('wrong: ' + name) };
            check('globalThis', globalThis.URL === URL && globalThis.globalThis === globalThis);
            check('url', new URL('/a?b=1', 'https://x.org').searchParams.get('b') === '1');
            check('params', new URLSearchParams({ a: 'b c' }).toString() === 'a=b+c');
            check('text', new TextDecoder().decode(new TextEncoder().encode('星')) === '星');
            check('base64', atob(btoa('hi')) === 'hi');
            check('clone', structuredClone({ a: [1] }).a[0] === 1);
            check('random', crypto.randomUUID().length === 36 && crypto.getRandomValues(new Uint8Array(4)).length === 4);
            const t = performance.now(); await new Promise((done) => setTimeout(done, 30));
            check('timers', performance.now() - t >= 25);
            let ticks = 0; await new Promise((done) => { const id = setInterval(() => { if (++ticks === 3) { clearInterval(id); done() } }, 5) });
            check('interval', ticks === 3);
            let never = false; clearTimeout(setTimeout(() => { never = true }, 5)); await new Promise((done) => setTimeout(done, 30)); check('clear', !never);
            let order = ''; queueMicrotask(() => { order += 'b' }); order += 'a'; await null; await null; check('microtask', order === 'ab');
            const control = new AbortController(); let heard = 0; control.signal.addEventListener('abort', () => heard++); control.abort(); control.abort();
            check('abort', control.signal.aborted && heard === 1 && control.signal.reason.name === 'AbortError');
            const target = new EventTarget(); let got = 0; target.addEventListener('x', (e) => { got += e.detail }, { once: true });
            target.dispatchEvent(new CustomEvent('x', { detail: 5 })); target.dispatchEvent(new CustomEvent('x', { detail: 5 })); check('events', got === 5);
            try { await fetch('https://nowhere.invalid/'); check('fetch', false) } catch (error) { check('fetch ' + error, error.name === 'HostError') }
            let frame = 0; requestAnimationFrame((time) => { frame = time }); set(['frame']); await new Promise((done) => setTimeout(done, 200)); check('frame', frame > 0);
            set([...out, 'done']);
          })() }, []);
          return h('view', {}, lines.map((line) => h('text', { key: line, value: line })));
        }");
    page.wait_text("frame").unwrap();
    for _ in 0..30 {
        page.session.drawn();
        std::thread::sleep(Duration::from_millis(10));
    }
    let node = page.wait_text("done").unwrap();
    assert_eq!(node.children.len(), 1, "{}", node.outline());
}

/// Commands a script writes, and what becomes of them.
#[test]
fn a_canvas_draws() {
    let page = app("
        const shape = new Path2D('M0 0 L10 0 A5 5 0 0 1 10 10 Z');
        const draw = (ctx, width, height) => {
          ctx.fillStyle = '#102030'; ctx.fillRect(0, 0, width, height);
          ctx.save(); ctx.translate(20, 10); ctx.rotate(Math.PI / 2); ctx.fillStyle = 'rgb(255 0 0 / 50%)'; ctx.fillRect(0, 0, 10, 5);
          ctx.beginPath(); ctx.rect(0, 0, 50, 50); ctx.clip(); ctx.strokeStyle = '$accent'; ctx.lineWidth = 3; ctx.setLineDash([4]); ctx.stroke(shape); ctx.restore();
          ctx.beginPath(); ctx.arc(30, 30, 10, 0, Math.PI * 2); const g = ctx.createLinearGradient(0, 0, 0, 60); g.addColorStop(0, 'red'); g.addColorStop(1, 'transparent'); ctx.fillStyle = g; ctx.fill();
          ctx.font = 'bold 20px sans-serif'; ctx.textAlign = 'center'; ctx.fillText('hello', 50, 40);
          log('wide ' + (ctx.measureText('hello').width > 30));
        };
        const App = () => h('canvas', { draw, label: 'a drawing', onPointerDown: (e) => log('down ' + e.x + ' ' + e.button) })");
    let node = page.wait(|node| node.kind == "canvas").unwrap();
    let picture = page.session.picture(node.text("canvas")).unwrap();
    use sctoolbox_plugins::canvas::{Ink, Item};
    let kinds: Vec<_> = picture
        .items
        .iter()
        .map(|item| match item {
            Item::Rect { rect, radius, .. } => format!("rect {rect:.0?} {radius}"),
            Item::Fill { contours, .. } => format!("fill {:.0?}", contours[0].points),
            Item::Clip { items, .. } => format!("clip {}", items.len()),
            Item::Text(text) => format!("text {} {}", text.text, text.style.bold),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "rect [0, 0, 300, 150] 0",
            "fill [[20, 10], [20, 20], [15, 20], [15, 10]]",
            "clip 1",
            "rect [20, 20, 20, 20] 10",
            "text hello true",
        ]
    );
    let Item::Clip { items, .. } = &picture.items[2] else { unreachable!() };
    let Item::Stroke { line, paint, .. } = &items[0] else { panic!("{items:?}") };
    assert_eq!(
        (line.width, &line.dash[..], &paint.ink),
        (3.0, &[4.0, 4.0][..], &Ink::Theme("accent".parse().unwrap(), 1.0))
    );
    page.session.happened(
        node.handler("onPointerDown").unwrap(),
        json!({ "type": "pointerdown", "x": 7, "y": 8, "button": 0 }),
    );
    page.session.happened(node.handler("onLayout").unwrap(), json!({ "type": "resize", "width": 600, "height": 300 }));
    settle();
    assert_eq!((lines(&page, "down 7 0"), lines(&page, "wide true")), (1, 2));
    let Item::Rect { rect, .. } = page.session.picture(node.text("canvas")).unwrap().items[0] else { panic!() };
    assert_eq!(rect, [0.0, 0.0, 600.0, 300.0]);
}

/// What is written shows without the page or the canvas being made again.
#[test]
fn a_bitmap_is_filled_by_the_script() {
    use sctoolbox_plugins::canvas::{Item, Source};
    use std::sync::{Arc, Mutex};
    let page = app("
        const { bitmap } = globalThis.sct ?? sct;
        const screen = bitmap(2, 1);
        const wrong = (run) => { try { run() } catch (error) { log('refused ' + error.message) } };
        wrong(() => screen.write(new Uint8Array(7)));
        wrong(() => bitmap(5000, 1));
        screen.write(new Uint8ClampedArray([1, 2, 3, 4, 5, 6, 7, 8]));
        const draw = (ctx) => { ctx.imageSmoothingEnabled = false; ctx.drawImage(screen, 0, 0, 20, 10); ctx.imageSmoothingEnabled = true; ctx.drawImage(screen, 0, 20) };
        const App = () => h('canvas', { draw, onPointerDown: () => screen.write(new Uint8Array(8).fill(9)) })");
    let node = page.wait(|node| node.kind == "canvas").unwrap();
    assert_eq!(lines(&page, "refused"), 2);
    let picture = page.session.picture(node.text("canvas")).unwrap();
    let [Item::Image(large), Item::Image(small)] = &picture.items[..] else { panic!("{:?}", picture.items) };
    assert_eq!((large.smooth, large.to, small.smooth), (false, [0.0, 0.0, 20.0, 10.0], true));
    let Source::Live(live) = &large.image.source else { panic!("not live") };
    let shown = Arc::new(Mutex::new(Vec::new()));
    let own = shown.clone();
    live.show_on(Arc::new(move |sheet| own.lock().unwrap().push(sheet)));
    page.session.happened(
        node.handler("onPointerDown").unwrap(),
        json!({ "type": "pointerdown", "x": 1, "y": 1, "button": 0 }),
    );
    settle();
    // Blue comes first on the screen.
    assert_eq!(*shown.lock().unwrap(), [vec![3, 2, 1, 4, 7, 6, 5, 8], vec![9; 8]]);
    assert!(Arc::ptr_eq(&picture, &page.session.picture(node.text("canvas")).unwrap()));
}

/// Whatever is in the buffer, reading it ends well and soon.
#[test]
fn a_canvas_survives_any_buffer() {
    use sctoolbox_plugins::canvas::{Metrics, Shelf, read};
    let metrics = Metrics::new(&[]);
    let mut shelf = Shelf::default();
    shelf.image(1, 2, 2, sctoolbox_plugins::canvas::Source::Asset("a.png".into())).unwrap();
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 16) as u32
    };
    let odd = [f32::NAN, f32::INFINITY, f32::MAX, -f32::MAX, f32::MIN_POSITIVE, 0.0, -0.0, 1.0, -1.0, 1e9, 3.5];
    let codes =
        [1, 2, 3, 4, 5, 6, 7, 8, 9, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 40, 41, 42, 43, 44, 45, 46, 47, 99];
    let counts = [6, 1, 2, 2, 4, 3, 3, 2, 14, 0, 2, 2, 4, 6, 8, 5, 4, 8, 0, 1, 2, 2, 2, 1, 4, 4, 5, 9, 3];
    let mut fine = 0;
    for round in 0..20_000 {
        let mut words = Vec::new();
        for _ in 0..random() % 40 {
            let i = random() as usize % codes.len();
            // Now and then with the wrong number of arguments.
            let count = if random() % 200 == 0 { random() % 20 } else { counts[i] };
            words.push(codes[i] | count << 8);
            for _ in 0..count {
                words.push(match random() % 4 {
                    0 => odd[random() as usize % odd.len()].to_bits(),
                    1 => random() % 4,
                    2 => random(),
                    _ => ((random() % 400) as f32 - 100.0).to_bits(),
                });
            }
        }
        let mut bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        if round % 50 == 0 {
            bytes.truncate(random() as usize % (bytes.len() + 1));
        }
        let _ = shelf.path("c", random() % 4, &bytes, random() % 9 == 0);
        fine += usize::from(read("c", &bytes, "[\"a\", \"\"]", &shelf, &metrics).is_ok());
    }
    assert!(fine > 500, "{fine}");
    // A count past the end, and far too many.
    assert!(read("c", &(22_u32 | 0xFF_FFFF << 8).to_le_bytes(), "[]", &shelf, &metrics).is_err());
    let rect: Vec<u8> = [44 | 4 << 8, 0, 0, 1.0_f32.to_bits(), 1.0_f32.to_bits()]
        .iter()
        .flat_map(|word: &u32| word.to_le_bytes())
        .collect();
    assert!(read("c", &rect.repeat(60_000), "[]", &shelf, &metrics).is_err());
    // A path of nothing but contours, again and again.
    let bytes = |words: &[u32]| words.iter().flat_map(|word| word.to_le_bytes()).collect::<Vec<u8>>();
    shelf.path("c", 1, &bytes(&[21 | 2 << 8, 0, 0, 29]).repeat(10_000), true).unwrap();
    let add = bytes(&[30 | 1 << 8, 1.0_f32.to_bits()]);
    assert!(read("c", &add.repeat(20), "[]", &shelf, &metrics).is_ok());
    assert!(read("c", &add.repeat(60), "[]", &shelf, &metrics).is_err());
}

#[test]
fn what_comes_and_goes_leaves_the_others_as_they_are() {
    let page = app("
        const App = () => { const [n, set] = useState(0); return h('view', {},
            n % 2 === 1 && h('text', { value: 'odd' }), [n > 1 && h('button', { label: 'two' })],
            h('button', { label: 'next' + n, key: undefined, onPress: () => set(n + 1) })) }");
    let id = |page: &sctoolbox_plugins::tree::Node| page.children.last().unwrap().id;
    let before = page.wait(|node| node.children.len() == 1).unwrap();
    for i in 0..3 {
        page.press(&format!("next{i}")).unwrap();
        let after =
            page.wait(|node| node.find(&|node| node.text("label") == format!("next{}", i + 1)).is_some()).unwrap();
        assert_eq!((after.children.len(), id(&after)), ([2, 2, 3][i], id(&before)));
    }
}

#[test]
fn a_font_from_the_package() {
    let folder = tempfile::tempdir().unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let path = folder.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    };
    let manifest = json!({
        "id": "test", "version": "1.0.0", "api": "1.0", "icon": "puzzle", "main": "main.js", "author": "test",
        "name": { "en": "Test" }, "description": { "en": "Test" },
    });
    write("manifest.json", manifest.to_string().as_bytes());
    write("assets/Own.otf", include_bytes!("../../../assets/SourceHanSansCN-Regular.otf"));
    write("main.js", format!("const __plugin = {{ default: (() => {{ {JSX}
        const wide = (ctx, font) => {{ ctx.font = font; return ctx.measureText('WWii').width }};
        const draw = (ctx) => log('widths ' + [wide(ctx, '100px sans-serif'), wide(ctx, 'bold 100px asset:Own.otf'), wide(ctx, '100px asset:none.ttf')].map(Math.round));
        return () => h('view', {{}}, h('canvas', {{ draw }}),
            h('text', {{ value: 'a', style: {{ fontFamily: 'asset:Own.otf', hover: {{ fontFamily: 'asset:Own.otf' }} }} }}), h('text', {{ value: 'b', style: {{ fontFamily: 'asset:none.ttf' }} }}));
    }})() }};").as_bytes());
    let package = Arc::new(Package::from_folder(folder.path(), &Modules::default()).unwrap());
    let page = Page::of(package, &Modules::default()).unwrap();
    let node = page.wait(|node| node.children.len() == 3).unwrap();
    settle();
    let family = |i: usize| node.children[i].style.as_ref().and_then(|style| style.font_family.clone());
    assert!(family(1).is_some_and(|name| name.starts_with("plugin-")), "{:?}", family(1));
    assert_eq!(node.children[1].style_in(&["hover"]).unwrap().font_family, family(1));
    assert_eq!(family(2), None);
    let log = page.session.log().join("\n");
    assert!(log.contains("no font \"none.ttf\""), "{log}");
    // Without a font of the app's, a test guesses its widths; the font's own are its own.
    let widths: Vec<f64> =
        log.split("widths ").nth(1).unwrap().lines().next().unwrap().split(',').map(|n| n.parse().unwrap()).collect();
    assert_eq!((widths[0], widths[2]), (200.0, 200.0), "{log}");
    assert!(widths[1] > 210.0, "{log}");
}
