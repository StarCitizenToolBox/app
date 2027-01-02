// Renders the v3 (Flutter) pages with the demo data in `demo/` and writes PNGs
// to docs/v4/baseline, as the visual reference for the v4 (rune) UI.
//
//   flutter test test/baseline/baseline_shots.dart
//   flutter test test/baseline/baseline_shots.dart --plain-name p4k_browse
//
// Named without the `_test` suffix so a plain `flutter test` skips it.
import 'dart:convert';
import 'dart:io';
import 'dart:ui' as ui;

import 'package:file_picker/file_picker.dart';
import 'package:fluent_ui/fluent_ui.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:go_router/go_router.dart';
import 'package:hive_ce/hive.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:starcitizen_doctor/app.dart';
import 'package:starcitizen_doctor/common/keybinding/sc_input.dart';
import 'package:starcitizen_doctor/common/rust/frb_generated.dart';
import 'package:starcitizen_doctor/common/utils/app_hive.dart';
import 'package:starcitizen_doctor/generated/l10n.dart';
import 'package:starcitizen_doctor/main.dart';
import 'package:starcitizen_doctor/provider/dcb_viewer.dart';
import 'package:starcitizen_doctor/provider/keybinding.dart';
import 'package:starcitizen_doctor/provider/unp4kc.dart';
import 'package:starcitizen_doctor/ui/guide/guide_ui.dart';
import 'package:starcitizen_doctor/ui/home/downloader/home_downloader_ui_model.dart';
import 'package:starcitizen_doctor/ui/home/home_ui_model.dart';
import 'package:starcitizen_doctor/ui/home/localization/localization_form_file_dialog_ui.dart';
import 'package:starcitizen_doctor/ui/home/localization/localization_ui_model.dart';
import 'package:starcitizen_doctor/ui/tools/keybinding/widgets/capture_dialog.dart';
import 'package:starcitizen_doctor/ui/tools/keybinding/widgets/keybinding_dialogs.dart';
import 'package:starcitizen_doctor/ui/tools/tools_ui_model.dart';
import 'package:starcitizen_doctor/widgets/src/dialog_move_area.dart';

import 'demo_env.dart';

const _size = Size(1280, 810);
const _outDir = 'docs/v4/baseline';
final _rust = DemoRustApi();
late DemoDirs _dirs;

Future<void> _loadFonts() async {
  final manifest = jsonDecode(await rootBundle.loadString('FontManifest.json')) as List;
  for (final family in manifest) {
    final loader = FontLoader(family['family']);
    for (final font in family['fonts']) {
      loader.addFont(rootBundle.load(font['asset']));
    }
    await loader.load();
  }
  // v3 asks for Consolas, and the code editor for the platform default font.
  final mono = Process.runSync('fc-match', ['-f', '%{file}', 'monospace']).stdout as String;
  for (final family in ['Consolas', 'FlutterTest', 'Ahem']) {
    await (FontLoader(family)..addFont(Future.value(File(mono).readAsBytesSync().buffer.asByteData()))).load();
  }
}

class _Shot {
  _Shot(this.tester, this.router, this.container);

  final WidgetTester tester;
  final GoRouter router;
  final ProviderContainer container;

  BuildContext get context => router.routerDelegate.navigatorKey.currentContext!;

  /// Advances real async work (files, isolates) and the fake clock in turn.
  Future<void> settle([int rounds = 25]) async {
    for (var i = 0; i < rounds; i++) {
      await tester.runAsync(() => Future<void>.delayed(const Duration(milliseconds: 4)));
      await tester.pump(const Duration(milliseconds: 40));
    }
  }

  Future<void> go(String path, {Object? extra}) async {
    router.push(path, extra: extra);
    await settle();
  }

  Future<void> save(String name) async {
    // Decode images outside the fake clock, then draw the final frame.
    await tester.runAsync(() async {
      for (final e in find.byType(Image).evaluate()) {
        await precacheImage((e.widget as Image).image, e);
      }
    });
    await settle(4);
    final boundary = tester.renderObject<RenderRepaintBoundary>(find.byKey(const ValueKey('shot')));
    await tester.runAsync(() async {
      final image = await boundary.toImage();
      final png = await image.toByteData(format: ui.ImageByteFormat.png);
      File('$_outDir/$name.png').writeAsBytesSync(png!.buffer.asUint8List());
      image.dispose();
    });
  }
}

/// [realGameDir] points the pages at the temp game folder (keybinding, advanced localization).
void _shot(
  String name,
  Future<void> Function(_Shot s) body, {
  bool realGameDir = false,
  String workingVersion = '',
  bool downloads = true,
  bool stallP4k = false,
}) {
  testWidgets(name, (tester) async {
    tester.view.physicalSize = _size;
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    _rust
      ..hasDownloads = downloads
      ..stallP4k = stallP4k;
    final game = realGameDir ? _dirs.game : null;

    final container = ProviderContainer(
      overrides: [
        appGlobalModelProvider.overrideWith(() => DemoAppGlobal(demoGlobalState(_dirs))),
        homeUIModelProvider.overrideWith(() => DemoHome(game)),
        localizationUIModelProvider.overrideWith(() => DemoLocalization(workingVersion: workingVersion)),
        toolsUIModelProvider.overrideWith(() => DemoTools(game)),
        keybindingEnvironmentProvider.overrideWithValue(demoKeybindingEnv(_dirs)),
        // Same routes, starting past the splash screen.
        routerProvider.overrideWith(
          (ref) => GoRouter(
            initialLocation: '/index',
            observers: [DialogRouteObserver.instance],
            routes: router(ref).configuration.routes,
          ),
        ),
      ],
    );
    final errors = <String>[];
    final previous = FlutterError.onError;
    // v3 has layout overflow warnings of its own; list them without failing the shot.
    FlutterError.onError = (d) => errors.add(d.exceptionAsString().split('\n').first);
    try {
      await tester.pumpWidget(
        UncontrolledProviderScope(
          container: container,
          child: const RepaintBoundary(key: ValueKey('shot'), child: App()),
        ),
      );
      final s = _Shot(tester, container.read(routerProvider), container);
      await s.settle();
      await body(s);
      await s.save(name);
    } finally {
      await tester.pumpWidget(const SizedBox());
      container.dispose();
      // Let the one-second polling loops see they were disposed.
      await tester.pump(const Duration(seconds: 2));
      await tester.pump(const Duration(days: 2));
      FlutterError.onError = previous;
    }
    if (errors.isNotEmpty) debugPrint('[$name] ${errors.toSet().join(' | ')}');
  });
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  setUpAll(() async {
    _dirs = DemoDirs(await Directory.systemTemp.createTemp('sctoolbox_baseline_'))..create();
    Directory(_outDir).createSync(recursive: true);
    RustLib.initMock(api: _rust);
    await S.load(const Locale('zh', 'CN'));
    await _loadFonts();
    HttpOverrides.global = DemoHttpOverrides();
    FilePickerPlatform.instance = DemoFilePicker('demo/p4k/chinese.ini');
    Hive.init(AppHive.dbDirFor(_dirs.support));
    final box = await AppHive.openBox('app_conf');
    await box.put('guide_version', GuideUI.version);

    final messenger = TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(const MethodChannel('window_manager'), (call) async {
      if (call.method == 'getBounds') return {'x': 0.0, 'y': 0.0, 'width': _size.width, 'height': _size.height};
      // Unfocused, so the nebula stays on its first frame.
      return call.method.startsWith('is') ? false : null;
    });
    messenger.setMockMethodCallHandler(
      const MethodChannel('plugins.flutter.io/path_provider'),
      (call) async => _dirs.root.path,
    );
  });

  tearDownAll(() async {
    await Hive.close();
    await _dirs.root.delete(recursive: true);
  });

  // ---- shell
  _shot('home', (s) async {});
  for (final (name, icon) in [
    ('tools', FluentIcons.toolbox),
    ('settings', FluentIcons.settings),
    ('about', FluentIcons.info),
  ]) {
    _shot(name, (s) async {
      await s.tester.tap(find.byIcon(icon).first);
      await s.settle(40);
    });
  }

  // ---- localization
  Future<void> openLocalization(_Shot s) async {
    await s.tester.tap(find.text(S.current.home_action_localization_management));
    await s.settle(40);
  }

  _shot('localization', openLocalization);
  _shot('localization_installing', openLocalization, workingVersion: '4.5.0(LIVE)_V4');
  _shot('localization_custom_file', (s) async {
    await openLocalization(s);
    showDialog(context: s.context, builder: (_) => const LocalizationFromFileDialogUI());
    await s.settle();
  });
  _shot('localization_advanced', (s) => s.go('/index/advanced_localization'), realGameDir: true);

  // ---- downloader
  _shot('downloader', (s) async {
    await s.settle(60);
    await s.go('/index/downloader');
    await s.settle(60);
  });
  _shot('downloader_empty', (s) => s.go('/index/downloader'), downloads: false);
  _shot('downloader_speed_limit', (s) async {
    await s.go('/index/downloader');
    s.container.read(homeDownloaderUIModelProvider.notifier).onTapButton(s.context, 'settings');
    await s.settle();
  });

  // ---- p4k viewer
  Unp4kCModel p4k(_Shot s) => s.container.read(unp4kCModelProvider.notifier);
  Future<void> openP4k(_Shot s, {String dir = r'\data\libs\config\'}) async {
    await s.go('/tools/unp4kc');
    await s.settle(40);
    p4k(s).changeDir(dir, fullPath: true);
    await s.settle();
  }

  _shot('p4k_loading', (s) => s.go('/tools/unp4kc'), stallP4k: true);
  _shot('p4k_root', (s) => openP4k(s, dir: r'\data\'));
  _shot('p4k_browse_text', (s) async {
    await openP4k(s);
    p4k(s).openFile(r'\data\libs\config\defaultprofile.xml');
    await s.settle(40);
  });
  _shot('p4k_browse_image', (s) async {
    await openP4k(s);
    p4k(s).openFile(r'\data\libs\config\loading_backdrop.dds');
    await s.settle(40);
  });
  _shot('p4k_search', (s) async {
    await openP4k(s, dir: r'\data\');
    p4k(s).setSearchScope(true);
    p4k(s).search('gladius');
    await s.settle(60);
  });
  _shot('p4k_multi_select', (s) async {
    await openP4k(s);
    p4k(s).enterMultiSelectMode();
    for (final f in ['defaultprofile.xml', 'uiassignments.xml', 'flashassets.cfg']) {
      p4k(s).toggleSelectItem('\\data\\libs\\config\\$f');
    }
    await s.settle();
  });
  _shot('p4k_models', (s) async {
    await openP4k(s);
    p4k(s).setViewMode(Unp4kViewMode.modelBrowser);
    await s.settle();
  });
  _shot('p4k_music', (s) async {
    await openP4k(s);
    p4k(s).setViewMode(Unp4kViewMode.musicBrowser);
    await s.settle();
  });

  // ---- dcb viewer
  DcbViewerModel dcb(_Shot s) => s.container.read(dcbViewerModelProvider.notifier);
  Future<void> openDcb(_Shot s) async {
    await s.go('/tools/dcb_viewer', extra: {'path': '${_dirs.root.path}/Game2.dcb'});
    dcb(s).selectRecord(s.container.read(dcbViewerModelProvider).allRecords.first);
    await s.settle(40);
  }

  _shot('dcb_select_file', (s) => s.go('/tools/dcb_viewer'));
  _shot('dcb_browse', openDcb);
  _shot('dcb_search', (s) async {
    await openDcb(s);
    dcb(s).searchFullText('hardpoint_weapon');
    await s.settle();
  });

  // ---- keybinding
  KeybindingModel kb(_Shot s) => s.container.read(keybindingModelProvider.notifier);
  Future<void> openKeybinding(_Shot s) async {
    // Loaded ahead from the temp folder, so the page can carry the demo path in its title.
    s.container.listen(keybindingModelProvider, (_, _) {});
    kb(s).load(_dirs.game);
    await s.settle(40);
    await s.go('/tools/keybinding', extra: {'path': homeJson['installedPath']});
  }

  _shot('keybinding', (s) async {
    await openKeybinding(s);
    kb(s).selectAction('spaceship_movement/v_afterburner');
    await s.settle();
  }, realGameDir: true);
  _shot('keybinding_conflicts', (s) async {
    await openKeybinding(s);
    kb(s).toggleOnlyConflicts();
    await s.settle();
  }, realGameDir: true);
  _shot('keybinding_devices', (s) async {
    await openKeybinding(s);
    await s.go('/tools/keybinding/devices');
    await s.settle();
  }, realGameDir: true);
  _shot('keybinding_capture', (s) async {
    await openKeybinding(s);
    final action = s.container.read(keybindingModelProvider).data!.profile.actionsById['spaceship_movement/v_afterburner']!;
    showCaptureDialog(s.context, kb(s), action, ScDeviceType.joystick);
    await s.settle();
  }, realGameDir: true);
  _shot('keybinding_save', (s) async {
    await openKeybinding(s);
    final action = s.container.read(keybindingModelProvider).data!.profile.actionsById['spaceship_movement/v_afterburner']!;
    kb(s).resetAction(action);
    showSaveDialog(s.context, kb(s));
    await s.settle();
  }, realGameDir: true);
}
