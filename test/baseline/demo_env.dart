import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'package:fluent_ui/fluent_ui.dart' show FluentIcons, Icon, IconData, Locale;

import 'package:archive/archive_io.dart';
import 'package:file_picker/file_picker.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';
import 'package:font_awesome_flutter/font_awesome_flutter.dart';
import 'package:path/path.dart' as p;
import 'package:starcitizen_doctor/app.dart';
import 'package:starcitizen_doctor/common/keybinding/sc_input_source.dart';
import 'package:starcitizen_doctor/common/rust/api/downloader_api.dart';
import 'package:starcitizen_doctor/common/rust/api/unp4k_api.dart';
import 'package:starcitizen_doctor/common/rust/frb_generated.dart';
import 'package:starcitizen_doctor/data/app_placard_data.dart';
import 'package:starcitizen_doctor/data/app_version_data.dart';
import 'package:starcitizen_doctor/data/app_web_localization_versions_data.dart';
import 'package:starcitizen_doctor/data/citizen_news_data.dart';
import 'package:starcitizen_doctor/data/countdown_festival_item_data.dart';
import 'package:starcitizen_doctor/data/input_method_api_data.dart';
import 'package:starcitizen_doctor/data/localization_extension_api_data.dart';
import 'package:starcitizen_doctor/data/sc_localization_data.dart';
import 'package:starcitizen_doctor/generated/l10n.dart';
import 'package:starcitizen_doctor/ui/home/home_ui_model.dart';
import 'package:starcitizen_doctor/ui/home/localization/localization_ui_model.dart';
import 'package:starcitizen_doctor/ui/tools/tools_ui_model.dart';

/// Demo data lives in `demo/` so the v4 (rune) build renders the same content.
String demoText(String path) => File('demo/$path').readAsStringSync();

dynamic demoJson(String path) => jsonDecode(demoText(path));

final Map<String, dynamic> homeJson = demoJson('home.json');
final Map<String, dynamic> localizationJson = demoJson('localization.json');

/// Temp folders standing in for the app support dir and a game install.
class DemoDirs {
  DemoDirs(this.root);

  final Directory root;

  String get support => p.join(root.path, 'support');

  String get game => p.join(root.path, 'StarCitizen', 'LIVE');

  /// Lays out what the real models read from disk. Data.p4k is a stub: its
  /// keybinding extraction is pre-cached and everything else goes to [DemoRustApi].
  void create() {
    void write(String path, List<int> bytes) => File(path)
      ..createSync(recursive: true)
      ..writeAsBytesSync(bytes);
    void text(String path, String s) => write(path, utf8.encode(s));

    final p4k = p.join(game, 'Data.p4k');
    text(p4k, 'demo');
    final stat = File(p4k).statSync();
    final cache = p.join(
      support,
      'keybinding_cache',
      'LIVE',
      '${stat.size}_${stat.modified.millisecondsSinceEpoch}',
    );
    text(p.join(cache, 'defaultProfile.xml'), demoText('keybinding/defaultProfile.xml'));
    text(p.join(cache, 'global_english.ini'), demoText('keybinding/global_english.ini'));
    text(p.join(game, 'build_manifest.id'), '{"Data": {"Version": "4.5.0.10801221"}}');
    text(p.join(game, 'data', 'system.cfg'), 'sys_languages=chinese_(simplified)\ng_language=chinese_(simplified)\n');
    text(
      p.join(game, 'data', 'Localization', 'chinese_(simplified)', 'global.ini'),
      demoText('keybinding/global_chinese.ini'),
    );
    text(
      p.join(game, 'user', 'client', '0', 'Profiles', 'default', 'actionmaps.xml'),
      demoText('keybinding/actionmaps.xml'),
    );
    text(p.join(root.path, 'Game2.dcb'), 'demo');

    // The advanced localization page reads the first listed version's archive.
    final ini = utf8.encode(demoText('p4k/chinese.ini'));
    final tar = TarEncoder().encodeBytes(
      Archive()..addFile(ArchiveFile('global.ini', ini.length, ini)),
    );
    final name = (localizationJson['versions'] as List).first['versionName'];
    write('$support\\Localizations\\$name.sclang'.replaceAll('\\', '/'), GZipEncoder().encodeBytes(tar));
  }
}

DownloadTaskInfo _task(Map<String, dynamic> j) => DownloadTaskInfo(
  id: BigInt.from(j['id']),
  name: j['name'],
  status: DownloadTaskStatus.values.byName(j['status']),
  totalBytes: BigInt.from(j['totalBytes']),
  downloadedBytes: BigInt.from(j['downloadedBytes']),
  uploadedBytes: BigInt.from(j['uploadedBytes']),
  downloadSpeed: BigInt.from(j['downloadSpeed']),
  uploadSpeed: BigInt.from(j['uploadSpeed']),
  progress: (j['progress'] as num).toDouble(),
  numPeers: BigInt.from(j['numPeers']),
  outputFolder: j['outputFolder'],
);

/// Serves the demo data in place of the Rust library. Anything not listed
/// throws, which the app treats like a failed call; that includes all HTTP.
class DemoRustApi implements RustLibApi {
  bool hasDownloads = true;

  /// Keeps `p4KOpen` pending to capture the loading view.
  bool stallP4k = false;

  final Map<String, dynamic> _downloads = demoJson('downloads.json');
  final List _index = demoJson('p4k/index.json');

  @override
  dynamic noSuchMethod(Invocation invocation) => throw UnimplementedError('demo: ${invocation.memberName}');

  // ---- downloader
  @override
  bool crateApiDownloaderApiDownloaderHasPendingSessionTasks({required String workingDir}) => hasDownloads;

  @override
  Future<void> crateApiDownloaderApiDownloaderInit({
    required String workingDir,
    required String defaultDownloadDir,
    int? uploadLimitBps,
    int? downloadLimitBps,
  }) async {}

  @override
  Future<DownloadGlobalStat> crateApiDownloaderApiDownloaderGetGlobalStats() async {
    final s = _downloads['globalStat'];
    return DownloadGlobalStat(
      downloadSpeed: BigInt.from(s['downloadSpeed']),
      uploadSpeed: BigInt.from(s['uploadSpeed']),
      numActive: BigInt.from(s['numActive']),
      numWaiting: BigInt.from(s['numWaiting']),
    );
  }

  @override
  Future<List<DownloadTaskInfo>> crateApiDownloaderApiDownloaderGetAllTasks() async => [
    for (final t in [..._downloads['tasks'], ..._downloads['completed']]) _task(t),
  ];

  @override
  Future<int> crateApiDownloaderApiDownloaderRemoveCompletedTasks() async => 0;

  // ---- p4k
  @override
  Future<void> crateApiUnp4KApiP4KOpen({required String p4KPath}) =>
      stallP4k ? Completer<void>().future : Future.value();

  @override
  Future<void> crateApiUnp4KApiP4KClose() async {}

  @override
  Future<P4kFileIndex> crateApiUnp4KApiP4KGetFileIndex() async => P4kFileIndex(
    names: utf8.encode(_index.map((e) => e['name']).join('\n')),
    sizes: Uint64List.fromList([for (final e in _index) e['size'] as int]),
    compressedSizes: Uint64List.fromList([for (final e in _index) e['compressedSize'] as int]),
    datesModified: Int64List.fromList([for (final e in _index) e['dateModified'] as int]),
  );

  @override
  Future<Uint8List> crateApiUnp4KApiP4KExtractToMemory({required String filePath}) async {
    final lower = filePath.toLowerCase();
    if (lower.endsWith('global.ini')) return utf8.encode(demoText('p4k/english.ini'));
    return utf8.encode(demoText('p4k/preview.xml'));
  }

  @override
  Future<(Uint8List, DdsPngDebug)> crateApiUnp4KApiP4KExtractDdsAsPng({required String filePath}) async =>
      (File('assets/sc_logo.png').readAsBytesSync(), DdsPngDebug(
        requestedPath: filePath,
        basePath: filePath,
        partCount: BigInt.one,
        reconstructed: false,
        decodeMode: 'demo',
        width: 0,
        height: 0,
      ));

  // ---- dcb
  @override
  Future<bool> crateApiUnp4KApiDcbIsDataforge({required List<int> data}) async => true;

  @override
  Future<void> crateApiUnp4KApiDcbOpen({required List<int> data}) async {}

  @override
  Future<void> crateApiUnp4KApiDcbClose() async {}

  @override
  Future<List<DcbRecordItem>> crateApiUnp4KApiDcbGetRecordList() async => [
    for (final (i, r) in (demoJson('dcb/records.json') as List).indexed)
      DcbRecordItem(path: r, index: BigInt.from(i)),
  ];

  @override
  Future<String> crateApiUnp4KApiDcbRecordToXml({required String path}) async => demoText('dcb/record.xml');

  @override
  Future<List<DcbSearchResult>> crateApiUnp4KApiDcbSearchAll({required String query}) async => [
    for (final r in demoJson('dcb/search.json') as List)
      DcbSearchResult(
        path: r['path'],
        index: BigInt.from(r['index']),
        matches: [
          for (final m in r['matches'])
            DcbSearchMatch(lineNumber: BigInt.from(m['lineNumber']), lineContent: m['lineContent']),
        ],
      ),
  ];
}

// ---- page models that would otherwise scan the disk or go online

class DemoAppGlobal extends AppGlobalModel {
  DemoAppGlobal(this.initial);

  final AppGlobalState initial;

  @override
  AppGlobalState build() => initial;
}

class DemoHome extends HomeUIModel {
  DemoHome(this.gamePath);

  /// Real folder behind the pages that read the game dir; null shows the demo path.
  final String? gamePath;

  @override
  HomeUIModelState build() {
    final paths = (homeJson['installPaths'] as List).cast<String>();
    return HomeUIModelState(
      appPlacardData: AppPlacardData.fromJson(homeJson['placard']),
      scInstalledPath: gamePath ?? homeJson['installedPath'],
      scInstallPaths: gamePath == null ? paths : [gamePath!],
      lastScreenInfo: homeJson['lastScreenInfo'],
      webLocalizationVersionsData: AppWebLocalizationVersionsData(rsi: '1', uex: '1', dps: '1'),
      localizationUpdateInfo: MapEntry(homeJson['localizationUpdateChannel'], true),
      scServerStatus: homeJson['serverStatus'],
      countdownFestivalListData: [
        for (final f in homeJson['festivals']) CountdownFestivalItemData.fromJson(f),
      ],
      citizenNewsData: CitizenNewsData.fromJson({
        'videos': homeJson['videos'],
        'articles': homeJson['articles'],
      }),
    );
  }

  @override
  Future<void> reScanPath() async {}

  @override
  Future<void> checkLocalizationUpdate({bool skipReload = false}) async {}
}

class DemoLocalization extends LocalizationUIModel {
  DemoLocalization({this.workingVersion = ''});

  final String workingVersion;

  @override
  LocalizationUIState build() {
    final j = localizationJson;
    return LocalizationUIState(
      selectedLanguage: j['selectedLanguage'],
      patchStatus: MapEntry(j['enabled'], j['installedVersion']),
      isInstalledAdvanced: j['advanced'],
      installedCommunityInputMethodSupportVersion: j['inputMethodVersion'],
      communityInputMethodLanguageData: InputMethodApiLanguageData(version: j['inputMethodVersion']),
      apiLocalizationData: {
        for (final v in j['versions']) v['versionName'] as String: ScLocalizationData.fromJson(v),
      },
      localizationExtensionList: [
        for (final e in j['extensions']) LocalizationExtensionItemData.fromJson(e),
      ],
      installedLocalizationExtensions: Map<String, String>.from(j['installedExtensions']),
      workingVersion: workingVersion,
    );
  }

  @override
  void checkUserCfg(context) {}
}

/// Demo paths plus the full Windows card list, in the real model's order. The
/// real loader gates cards on Platform.isWindows and measures the shader cache
/// of the machine it runs on. The seasonal yearly-report card is left out.
class DemoTools extends ToolsUIModel {
  DemoTools(this.gamePath);

  final String? gamePath;

  ToolsUIState _withPaths(ToolsUIState s) {
    final paths = (homeJson['installPaths'] as List).cast<String>();
    const launcher = r'C:\Program Files\Roberts Space Industries\RSI Launcher\RSI Launcher.exe';
    return s.copyWith(
      scInstalledPath: gamePath ?? homeJson['installedPath'],
      scInstallPaths: gamePath == null ? paths : [gamePath!],
      rsiLauncherInstalledPath: launcher,
      rsiLauncherInstallPaths: [launcher],
    );
  }

  @override
  ToolsUIState build() => _withPaths(ToolsUIState());

  @override
  Future<void> reScanPath(context, {bool checkActive = false, bool skipToast = false}) async =>
      state = _withPaths(state);

  @override
  Future<void> loadToolsCard(context, {bool skipPathScan = false}) async {
    final s = S.current;
    ToolsItemData icon(String k, String n, String i, IconData d) => ToolsItemData(k, n, i, Icon(d, size: 24));
    ToolsItemData fa(String k, String n, String i, FaIconData d) => ToolsItemData(k, n, i, FaIcon(d, size: 24));
    state = state.copyWith(
      items: [
        icon('keybinding', s.tools_action_keybinding, s.tools_action_keybinding_info, FluentIcons.keyboard_classic),
        icon('systemnfo', s.tools_action_view_system_info, s.tools_action_info_view_critical_system_info, FluentIcons.system),
        fa(
          'p4k_downloader',
          s.tools_action_p4k_download_repair,
          '${s.tools_action_info_p4k_download_repair_deprecation}\n\n'
              '${s.tools_action_info_p4k_download_repair_tip("4.5.0-LIVE")}',
          FontAwesomeIcons.download,
        ),
        icon(
          'hosts_booster',
          s.tools_action_hosts_acceleration_experimental,
          s.tools_action_info_hosts_acceleration_experimental_tip,
          FluentIcons.virtual_network,
        ),
        icon('log_analyze', s.log_analyzer_title, s.log_analyzer_description, FluentIcons.analytics_logo),
        icon(
          'rsilauncher_enhance_mod',
          s.tools_rsi_launcher_enhance_title,
          s.tools_action_rsi_launcher_enhance_info,
          FluentIcons.c_plus_plus,
        ),
        icon('reinstall_eac', s.tools_action_reinstall_easyanticheat, s.tools_action_info_reinstall_eac, FluentIcons.game),
        icon('rsilauncher_admin_mode', s.tools_action_rsi_launcher_admin_mode, s.tools_action_info_run_rsi_as_admin, FluentIcons.admin),
        fa('unp4kc', s.tools_action_unp4k, s.tools_action_unp4k_info, FontAwesomeIcons.fileZipper),
        icon('dcb_viewer', s.tools_action_dcb_viewer, s.tools_action_dcb_viewer_info, FluentIcons.database),
        icon(
          'graphics_renderer',
          s.tools_action_switch_graphics_renderer,
          s.tools_action_switch_graphics_renderer_info(s.tools_graphics_renderer_vulkan),
          FluentIcons.video,
        ),
        fa('clean_shaders', s.tools_action_clear_shader_cache, s.tools_action_info_shader_cache_issue('1024.0000'), FontAwesomeIcons.shapes),
        fa('photography_mode', s.tools_action_open_photography_mode, s.tools_action_info_one_key_close_lens_shake, FontAwesomeIcons.camera),
        fa('add_nvme_settings', s.tools_action_write_nvme_registry_patch, s.tools_action_info_manual_nvme_patch, FontAwesomeIcons.cashRegister),
      ],
    );
  }
}

AppGlobalState demoGlobalState(DemoDirs dirs) => AppGlobalState(
  deviceUUID: 'demo',
  applicationSupportDir: dirs.support,
  applicationBinaryModuleDir: p.join(dirs.support, 'modules'),
  networkVersionData: AppVersionData(lastVersion: '3.4.1', lastVersionCode: 88),
  appLocale: const Locale('zh', 'CN'),
  windowsVersion: 11,
);

const demoSticks = [
  KbInputDevice(id: 'dev-r', name: 'VKB-Sim Gladiator NXT R', vendorId: 0x231D, productId: 0x0200),
  KbInputDevice(id: 'dev-l', name: 'VKB-Sim Gladiator NXT L', vendorId: 0x231D, productId: 0x0201),
  KbInputDevice(id: 'xinput0', name: 'Xbox Controller 1', vendorId: 0, productId: 0, isXInput: true),
];

KeybindingEnvironment demoKeybindingEnv(DemoDirs dirs) => KeybindingEnvironment(
  cacheRoot: dirs.support,
  listDevices: () async => demoSticks,
  captureStart: () => const Stream.empty(),
  captureStop: () async {},
  isGameRunning: () async => false,
);

base class _PickedFile extends PlatformFile {
  _PickedFile(this.uri);

  @override
  final Uri uri;

  @override
  String get name => uri.pathSegments.last;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// "Selects" the demo translation file.
class DemoFilePicker extends FilePickerPlatform {
  DemoFilePicker(this.path);

  final String path;

  @override
  Future<PlatformFile?> pickFile({
    String? dialogTitle,
    String? initialDirectory,
    FileType type = FileType.any,
    List<String>? allowedExtensions,
    Function(FilePickerStatus)? onFileLoading,
    int compressionQuality = 0,
    AndroidOptions androidOptions = const AndroidOptions(),
    DarwinOptions darwinOptions = const DarwinOptions(),
    WindowsOptions windowsOptions = const WindowsOptions(),
    LinuxOptions linuxOptions = const LinuxOptions(),
    WebOptions webOptions = const WebOptions(),
  }) async => _PickedFile(File(path).absolute.uri);
}

/// Answers every image request with a bundled picture; nothing goes online.
class DemoHttpOverrides extends HttpOverrides {
  @override
  HttpClient createHttpClient(SecurityContext? context) => _DemoHttpClient();
}

class _DemoHttpClient implements HttpClient {
  @override
  dynamic noSuchMethod(Invocation invocation) {
    if (invocation.isSetter) return null;
    for (final arg in invocation.positionalArguments) {
      if (arg is Uri) return Future<HttpClientRequest>.value(_DemoRequest(arg));
    }
    return null;
  }
}

class _DemoRequest implements HttpClientRequest {
  _DemoRequest(this.uri);

  @override
  final Uri uri;

  @override
  final HttpHeaders headers = _DemoHeaders();

  @override
  Future<HttpClientResponse> close() async => _DemoResponse(
    File('assets/countdown/${uri.path.contains('2') ? 'ilw' : 'iae'}.png').readAsBytesSync(),
  );

  @override
  dynamic noSuchMethod(Invocation invocation) => null;
}

class _DemoHeaders implements HttpHeaders {
  @override
  dynamic noSuchMethod(Invocation invocation) => null;
}

class _DemoResponse extends StreamView<List<int>> implements HttpClientResponse {
  _DemoResponse(List<int> bytes) : contentLength = bytes.length, super(Stream.value(bytes));

  @override
  final int contentLength;

  @override
  int get statusCode => 200;

  @override
  HttpClientResponseCompressionState get compressionState => HttpClientResponseCompressionState.notCompressed;

  @override
  final HttpHeaders headers = _DemoHeaders();

  @override
  dynamic noSuchMethod(Invocation invocation) => null;
}
