// ignore_for_file: avoid_build_context_in_providers
import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:archive/archive_io.dart';
import 'package:fluent_ui/fluent_ui.dart';
import 'package:flutter/foundation.dart';
import 'package:freezed_annotation/freezed_annotation.dart';
import 'package:hive_ce/hive.dart';
import 'package:starcitizen_doctor/common/utils/app_hive.dart';
import 'package:riverpod_annotation/riverpod_annotation.dart';
import 'package:starcitizen_doctor/api/analytics.dart';
import 'package:starcitizen_doctor/api/api.dart';
import 'package:starcitizen_doctor/common/conf/conf.dart';
import 'package:starcitizen_doctor/common/conf/url_conf.dart';
import 'package:starcitizen_doctor/common/io/rs_http.dart';
import 'package:starcitizen_doctor/common/utils/log.dart';
import 'package:starcitizen_doctor/common/utils/provider.dart';
import 'package:starcitizen_doctor/data/input_method_api_data.dart';
import 'package:starcitizen_doctor/data/localization_extension_api_data.dart';
import 'package:starcitizen_doctor/data/sc_localization_data.dart';
import 'package:starcitizen_doctor/generated/no_l10n_strings.dart';
import 'package:starcitizen_doctor/ui/home/home_ui_model.dart';
import 'package:starcitizen_doctor/ui/tools/dialogs/vehicle_sorting_dialog_ui.dart';
import 'package:starcitizen_doctor/widgets/widgets.dart';
import 'package:url_launcher/url_launcher_string.dart';

import 'package:starcitizen_doctor/common/rust/api/win32_api.dart' as win32;

import 'localization_channel_policy.dart';
import 'localization_extension_selector.dart';

part 'localization_ui_model.g.dart';

part 'localization_ui_model.freezed.dart';

@freezed
abstract class LocalizationUIState with _$LocalizationUIState {
  factory LocalizationUIState({
    String? selectedLanguage,
    String? installedCommunityInputMethodSupportVersion,
    InputMethodApiLanguageData? communityInputMethodLanguageData,
    Map<String, ScLocalizationData>? apiLocalizationData,
    String? apiLocalizationLoadError,
    @Default("") String workingVersion,
    MapEntry<bool, String>? patchStatus,
    bool? isInstalledAdvanced,
    List<String>? customizeList,
    List<LocalizationExtensionItemData>? localizationExtensionList,
    Map<String, String>? installedLocalizationExtensions, // file -> version
  }) = _LocalizationUIState;
}

@riverpod
class LocalizationUIModel extends _$LocalizationUIModel {
  static const languageSupport = {
    "chinese_(simplified)": NoL10n.langZHS,
    "chinese_(traditional)": NoL10n.langZHT,
  };

  Directory get _downloadDir => Directory(
    "${appGlobalState.applicationSupportDir}\\Localizations".platformPath,
  );

  Directory getDownloadDir() => _downloadDir;

  Directory get _scDataDir => Directory(
    "${ref.read(homeUIModelProvider).scInstalledPath}\\data".platformPath,
  );

  File get _cfgFile =>
      File("${_scDataDir.absolute.path}\\system.cfg".platformPath);

  StreamSubscription? _customizeDirListenSub;

  String get _scInstallPath => ref.read(homeUIModelProvider).scInstalledPath!;

  bool _isDisposed = false;

  bool get _isAlive => !_isDisposed && ref.mounted;

  void _updateStateIfAlive(
    LocalizationUIState Function(LocalizationUIState current) updater,
  ) {
    if (!_isAlive) return;
    state = updater(state);
  }

  @override
  LocalizationUIState build() {
    state = LocalizationUIState(selectedLanguage: languageSupport.keys.first);
    ref.onDispose(() {
      _isDisposed = true;
      _customizeDirListenSub?.cancel();
      _customizeDirListenSub = null;
    });
    _init();
    return state;
  }

  Future<void> _init() async {
    if (_scInstallPath == "not_install") {
      return;
    }
    final appConfBox = await AppHive.openBox("app_conf");
    final lang = await appConfBox.get(
      "localization_selectedLanguage",
      defaultValue: languageSupport.keys.first,
    );
    _updateStateIfAlive((current) => current.copyWith(selectedLanguage: lang));
    // fix for ui performance
    await Future.delayed(Duration(milliseconds: 250));
    if (!_isAlive) return;
    await _loadData();
  }

  final Map<String, Map<String, ScLocalizationData>>
  _allVersionLocalizationData = {};

  Future<void> _loadCommunityInputMethodData() async {
    try {
      final data = await Api.getCommunityInputMethodIndexData();
      if (!_isAlive) return;
      if (data.enable ?? false) {
        final lang = state.selectedLanguage;
        if (lang != null) {
          final l = data.languages?[lang];
          if (l != null) {
            _updateStateIfAlive(
              (current) =>
                  current.copyWith(communityInputMethodLanguageData: l),
            );
            dPrint("loadCommunityInputMethodData: ${l.toJson()}");
          }
        }
      }
    } catch (e) {
      dPrint("loadCommunityInputMethodData error: $e");
    }
  }

  Future<void> _loadLocalizationExtensionData() async {
    try {
      final data = await Api.getLocalizationExtensionIndexData();
      if (!_isAlive) return;
      if (data.enable ?? false) {
        final lang = state.selectedLanguage;
        if (lang != null) {
          final l = data.languages?[lang];
          if (l != null && l.isNotEmpty) {
            _updateStateIfAlive(
              (current) => current.copyWith(localizationExtensionList: l),
            );
            dPrint("loadLocalizationExtensionData: ${l.length} extensions");
          } else {
            _updateStateIfAlive(
              (current) => current.copyWith(localizationExtensionList: []),
            );
          }
        }
      } else {
        _updateStateIfAlive(
          (current) => current.copyWith(localizationExtensionList: []),
        );
      }
    } catch (e) {
      dPrint("loadLocalizationExtensionData error: $e");
      _updateStateIfAlive(
        (current) => current.copyWith(localizationExtensionList: []),
      );
    }
  }

  /// Bumped by every [_loadData]; a load that is no longer the latest drops
  /// its results, so an older request finishing last cannot overwrite a newer
  /// one (refresh, language or install path changes can overlap).
  int _loadGeneration = 0;

  Future<void> _loadData() async {
    final generation = ++_loadGeneration;
    bool isCurrent() => _isAlive && generation == _loadGeneration;
    _allVersionLocalizationData.clear();
    await _updateStatus();
    if (!isCurrent()) return;
    await _loadCommunityInputMethodData();
    if (!isCurrent()) return;
    await _loadLocalizationExtensionData();
    if (!isCurrent()) return;
    _updateStateIfAlive(
      (current) => current.copyWith(apiLocalizationLoadError: null),
    );
    for (var lang in languageSupport.keys) {
      try {
        final l = await Api.getScLocalizationData(lang);
        if (!isCurrent()) return;
        if (lang == state.selectedLanguage) {
          final isPTU = !_scInstallPath.contains("LIVE");
          final apiLocalizationData = isPTU
              ? selectPTULocalizations(l)
              : selectPULocalizations(l);
          _updateStateIfAlive(
            (current) =>
                current.copyWith(apiLocalizationData: apiLocalizationData),
          );
        }
        final map = <String, ScLocalizationData>{};
        for (var element in l) {
          map[element.versionName ?? ""] = element;
        }
        _allVersionLocalizationData[lang] = map;
      } catch (e, s) {
        dPrint("load localization data ($lang) error: $e\n$s");
        if (!isCurrent()) return;
        if (lang == state.selectedLanguage) {
          // An empty list plus the error, instead of a spinner that never ends.
          _updateStateIfAlive(
            (current) => current.copyWith(
              apiLocalizationData: {},
              apiLocalizationLoadError: e.toString(),
            ),
          );
        }
      }
    }
  }

  void checkUserCfg(BuildContext context) async {
    final userCfgFile = File("$_scInstallPath\\USER.cfg".platformPath);
    if (await userCfgFile.exists()) {
      final cfgString = await userCfgFile.readAsString();
      if (cfgString.contains("g_language") &&
          !cfgString.contains("g_language=${state.selectedLanguage}")) {
        if (!context.mounted) return;
        final ok = await showConfirmDialogs(
          context,
          S.current.localization_info_remove_incompatible_translation_params,
          Text(
            S.current.localization_info_incompatible_translation_params_warning,
          ),
          constraints: BoxConstraints(
            maxWidth: MediaQuery.of(context).size.width * .35,
          ),
        );
        if (ok == true) {
          var finalString = "";
          for (var item in cfgString.split("\n")) {
            if (!item.trim().startsWith("g_language")) {
              finalString = "$finalString$item\n";
            }
          }
          await userCfgFile.delete();
          await userCfgFile.create();
          await userCfgFile.writeAsString(finalString, flush: true);
          _loadData();
        }
      }
    }
  }

  Future<void> updateLangCfg(bool enable) async {
    final selectedLanguage = state.selectedLanguage!;
    final status = await _getLangCfgEnableLang(lang: selectedLanguage);
    final exists = await _cfgFile.exists();
    if (status == enable) {
      await _updateStatus();
      return;
    }
    StringBuffer newStr = StringBuffer();
    var str = <String>[];
    if (exists) {
      str = (await _cfgFile.readAsString()).replaceAll(" ", "").split("\n");
    }
    if (enable) {
      if (exists) {
        for (var value in str) {
          if (value.contains("sys_languages")) {
            value = "sys_languages=$selectedLanguage";
          } else if (value.contains("g_language")) {
            value = "g_language=$selectedLanguage";
          } else if (value.contains("g_languageAudio")) {
            value = "g_language=english";
          }
          if (value.trim().isNotEmpty) newStr.writeln(value);
        }
      }
      if (!newStr.toString().contains("sys_languages=$selectedLanguage")) {
        newStr.writeln("sys_languages=$selectedLanguage");
      }
      if (!newStr.toString().contains("g_language=$selectedLanguage")) {
        newStr.writeln("g_language=$selectedLanguage");
      }
      if (!newStr.toString().contains("g_languageAudio")) {
        newStr.writeln("g_languageAudio=english");
      }
    } else {
      if (exists) {
        for (var value in str) {
          if (value.contains("sys_languages=")) {
            continue;
          } else if (value.contains("g_language")) {
            continue;
          }
          newStr.writeln(value);
        }
      }
    }
    if (exists) await _cfgFile.delete(recursive: true);
    await _cfgFile.create(recursive: true);
    await _cfgFile.writeAsString(newStr.toString());
    await _updateStatus();
  }

  void goFeedback() {
    launchUrlString(URLConf.feedbackUrl);
  }

  VoidCallback? doDelIniFile() {
    return () async {
      final iniFile = File(
        "${_scDataDir.absolute.path}\\Localization\\${state.selectedLanguage}\\global.ini"
            .platformPath,
      );
      if (await iniFile.exists()) await iniFile.delete();
      await updateLangCfg(false);
      await _updateStatus();
    };
  }

  String getCustomizeFileName(String path) {
    return path.split("\\".platformPath).last;
  }

  Future<void> installFormString(
    StringBuffer globalIni,
    String versionName, {
    bool? advanced,
    bool isEnableCommunityInputMethod = false,
    bool isEnableVehicleSorting = false,
    List<LocalizationExtensionItemData>? extensions,
    Map<String, String>? preserveExtensions, // 保留的拓展信息（高级汉化时使用）
    BuildContext? context,
  }) async {
    dPrint("LocalizationUIModel -> installFormString $versionName");
    final iniFile = File(
      "${_scDataDir.absolute.path}\\Localization\\${state.selectedLanguage}\\global.ini"
          .platformPath,
    );
    if (versionName.isNotEmpty) {
      if (!globalIni.toString().endsWith("\n")) {
        globalIni.write("\n");
      }
      String? communityInputMethodVersion;
      String? communityInputMethodSupportData;

      if (isEnableCommunityInputMethod) {
        final data = state.communityInputMethodLanguageData;
        if (data != null) {
          communityInputMethodVersion = data.version;
          final str = await downloadOrGetCachedCommunityInputMethodSupportFile(
            data,
          );
          if (str.trim().isNotEmpty) {
            communityInputMethodSupportData = str;
          }
        }
      }

      if (communityInputMethodVersion != null) {
        globalIni.write(
          "_starcitizen_doctor_localization_community_input_method_version=$communityInputMethodVersion\n",
        );
      }
      if (communityInputMethodSupportData != null) {
        for (var line in communityInputMethodSupportData.split("\n")) {
          globalIni.write("$line\n");
        }
      }
      if (advanced ?? false) {
        globalIni.write("_starcitizen_doctor_localization_advanced=true\n");
      }

      if (extensions != null && extensions.isNotEmpty) {
        // 新格式：每个拓展一行，带版本号
        for (var ext in extensions) {
          if (ext.file != null && ext.version != null) {
            globalIni.write(
              "_starcitizen_doctor_localization_extensions_${ext.file}=${ext.version}\n",
            );
          }
        }
        final extensionData = await _loadExtensionData(extensions);
        _applyExtensions(globalIni, extensionData);
      } else if (preserveExtensions != null && preserveExtensions.isNotEmpty) {
        // 没有新拓展要安装，但有需要保留的拓展（高级汉化场景）
        for (var entry in preserveExtensions.entries) {
          globalIni.write(
            "_starcitizen_doctor_localization_extensions_${entry.key}=${entry.value}\n",
          );
        }
      }

      globalIni.write(
        "_starcitizen_doctor_localization_version=$versionName\n",
      );
    }

    var iniStringData = globalIni.toString().trim();

    if ((context?.mounted ?? false) && isEnableVehicleSorting) {
      if (!context!.mounted) return;
      final iniStringDataVN = ValueNotifier(iniStringData);
      final ok = await showConfirmDialogs(
        context,
        S.current.tools_vehicle_sorting_title,
        VehicleSortingDialogUi(iniStringData: iniStringDataVN),
        constraints: BoxConstraints(
          maxWidth: MediaQuery.of(context).size.width * .75,
        ),
      );
      if (ok) {
        iniStringData = iniStringDataVN.value;
      }
    }

    /// write ini
    if (await iniFile.exists()) {
      await iniFile.delete();
    }
    await iniFile.create(recursive: true);
    await iniFile.writeAsString("\uFEFF$iniStringData", flush: true);
    await updateLangCfg(true);
    await _updateStatus();
  }

  Future<Map<String, String>> _loadExtensionData(
    List<LocalizationExtensionItemData> extensions,
  ) async {
    final extensionData = <String, String>{};
    final box = await AppHive.openBox("localization_extension_data");

    for (var ext in extensions) {
      if (ext.file == null) continue;

      final cacheKey = "${state.selectedLanguage}_${ext.file}";
      final cachedVersion = box.get("${cacheKey}_version");

      if (cachedVersion != ext.version) {
        try {
          final data = await Api.getLocalizationExtensionData(
            ext.file!,
          ).timeout(_downloadTimeout);
          await box.put("${cacheKey}_data", data);
          await box.put("${cacheKey}_version", ext.version);
          extensionData[ext.file!] = data;
        } catch (e) {
          dPrint("Error loading extension ${ext.file}: $e");
        }
      } else {
        extensionData[ext.file!] =
            box.get("${cacheKey}_data")?.toString() ?? "";
      }
    }

    return extensionData;
  }

  static const int _maxChineseCharsForTitlePrefix = 10;

  (String, String)? _parseIniLine(String line) {
    final idx = line.indexOf("=");
    if (idx > 0) {
      return (line.substring(0, idx), line.substring(idx + 1));
    }
    return null;
  }

  void _applyExtensions(
    StringBuffer globalIni,
    Map<String, String> extensionData,
  ) {
    final globalIniLines = globalIni.toString().split("\n");
    final globalIniMap = <String, String>{};

    for (var line in globalIniLines) {
      final parsed = _parseIniLine(line);
      if (parsed != null) {
        globalIniMap[parsed.$1] = parsed.$2;
      }
    }

    for (var extContent in extensionData.values) {
      for (var line in extContent.split("\n")) {
        final parsed = _parseIniLine(line);
        if (parsed != null) {
          final key = parsed.$1;
          final extValue = parsed.$2;

          if (globalIniMap.containsKey(key)) {
            final originalValue = globalIniMap[key]!;
            final lowerKey = key.toLowerCase();

            if (lowerKey.contains("_title") &&
                _countChineseChars(originalValue) <=
                    _maxChineseCharsForTitlePrefix) {
              globalIniMap[key] = "$extValue$originalValue";
            } else {
              globalIniMap[key] = "$originalValue$extValue";
            }
          }
        }
      }
    }

    globalIni.clear();
    for (var line in globalIniLines) {
      final parsed = _parseIniLine(line);
      if (parsed != null) {
        final key = parsed.$1;
        if (globalIniMap.containsKey(key)) {
          globalIni.writeln("$key=${globalIniMap[key]}");
        } else {
          globalIni.writeln(line);
        }
      } else {
        globalIni.writeln(line);
      }
    }
  }

  int _countChineseChars(String text) {
    int count = 0;
    for (var char in text.runes) {
      if (char >= 0x4e00 && char <= 0x9fff) {
        count++;
      }
    }
    return count;
  }

  Future<Map<String, String>?> getCommunityInputMethodSupportData() async {
    final iniPath =
        "${_scDataDir.absolute.path}\\Localization\\${state.selectedLanguage}\\global.ini"
            .platformPath;
    final iniFile = File(iniPath);
    if (!await iniFile.exists()) {
      return {};
    }
    return parseCommunityInputMethodSupportData(await iniFile.readAsString());
  }

  /// Extracts the community input method table (ini key -> character) that
  /// [installFormString] appended to a `global.ini`. Returns null when the table is absent.
  static Map<String, String>? parseCommunityInputMethodSupportData(
    String iniContent,
  ) {
    final iniStringSplit = iniContent.split("\n");
    final communityInputMethodSupportData = <String, String>{};
    var b = false;
    for (var i = 0; i < iniStringSplit.length; i++) {
      final line = iniStringSplit[i];

      if (line.trim().startsWith(
        "_starcitizen_doctor_localization_community_input_method_version=",
      )) {
        b = true;
        continue;
      } else if (line.trim().startsWith(
        "_starcitizen_doctor_localization_version=",
      )) {
        b = false;
        return communityInputMethodSupportData;
      } else if (b) {
        final kv = line.split("=");
        if (kv.length == 2) {
          communityInputMethodSupportData[kv[0]] = kv[1];
        }
      }
    }
    return null;
  }

  Future<(String, String)>
  getIniContentWithoutCommunityInputMethodSupportData() async {
    final iniPath =
        "${_scDataDir.absolute.path}\\Localization\\${state.selectedLanguage}\\global.ini"
            .platformPath;
    final iniFile = File(iniPath);
    if (!await iniFile.exists()) {
      return ("", "");
    }
    final iniStringSplit = (await iniFile.readAsString()).split("\n");
    final sb = StringBuffer();
    var b = false;
    for (var i = 0; i < iniStringSplit.length; i++) {
      final line = iniStringSplit[i];

      if (line.trim().startsWith(
        "_starcitizen_doctor_localization_community_input_method_version=",
      )) {
        b = true;
        continue;
      } else if (line.trim().startsWith(
        "_starcitizen_doctor_localization_version=",
      )) {
        b = false;
        return (sb.toString(), line.split("=").last.trim());
      } else if (!b) {
        sb.writeln(line);
      }
    }
    return ("", "");
  }

  Future? doRemoteInstall(
    BuildContext context,
    ScLocalizationData value, {
    bool isEnableCommunityInputMethod = false,
    bool isEnableVehicleSorting = false,
    List<LocalizationExtensionItemData>? extensions,
  }) async {
    AnalyticsApi.touch("install_localization", label: value.versionName);

    final savePath = File(
      "${_downloadDir.absolute.path}\\${value.versionName}.sclang".platformPath,
    );
    state = state.copyWith(workingVersion: value.versionName!);
    try {
      if (!await savePath.exists()) {
        // download
        await downloadLocalizationFile(savePath, value);
      } else {
        dPrint("use cache $savePath");
      }

      await Future.delayed(const Duration(milliseconds: 300));
      // check file
      final globalIni = await compute(readArchive, savePath.absolute.path);
      if (globalIni.isEmpty) {
        throw S.current.localization_info_corrupted_file;
      }
      if (!context.mounted) return;
      await installFormString(
        globalIni,
        value.versionName ?? "",
        isEnableCommunityInputMethod: isEnableCommunityInputMethod,
        isEnableVehicleSorting: isEnableVehicleSorting,
        extensions: extensions,
        context: context,
      );
      AnalyticsApi.success("install_localization", label: value.versionName);
    } catch (e, s) {
      AnalyticsApi.failure(
        "install_localization",
        label: value.versionName,
        reason: AnalyticsApi.classifyError(e),
      );
      // The cached archive may be what failed; drop it even if the dialog
      // has gone away, so the next attempt downloads it again.
      try {
        if (await savePath.exists()) await savePath.delete();
      } catch (deleteError) {
        dPrint("doRemoteInstall: deleting $savePath failed: $deleteError");
      }
      if (context.mounted) {
        await showErrorWithDatabaseRepair(
          context,
          e,
          s,
          message: S.current.localization_info_installation_error(e),
        );
      } else {
        dPrint("doRemoteInstall failed: $e\n$s");
      }
    } finally {
      // Every exit path, including the early returns, must re-enable the
      // cards; otherwise they stay disabled for the rest of the session.
      state = state.copyWith(workingVersion: "");
    }
  }

  Future<String> downloadOrGetCachedCommunityInputMethodSupportFile(
    InputMethodApiLanguageData communityInputMethodData,
  ) async {
    final lang = state.selectedLanguage ?? "_";
    final box = await AppHive.openBox("community_input_method_data");
    final cachedVersion = box.get("${lang}_version");

    if (cachedVersion != communityInputMethodData.version) {
      final data = await Api.getCommunityInputMethodData(
        communityInputMethodData.file ?? "",
      ).timeout(_downloadTimeout);
      await box.put("${lang}_data", data);
      // Without the version the cache never hit: every install re-downloaded
      // the file and appended another copy to the box.
      await box.put("${lang}_version", communityInputMethodData.version);
      return data;
    }
    return box.get("${lang}_data").toString();
  }

  Future<void> downloadLocalizationFile(
    File savePath,
    ScLocalizationData value,
  ) async {
    dPrint("downloading file to $savePath");
    final downloadUrl =
        "${URLConf.gitlabLocalizationUrl}/archive/${value.versionName}.tar.gz";
    final r = await RSHttp.get(downloadUrl).timeout(
      _downloadTimeout,
      onTimeout: () => throw S.current.localization_info_download_timeout,
    );
    if (r.statusCode == 200 && r.data != null) {
      await savePath.create(recursive: true);
      await savePath.writeAsBytes(r.data!, flush: true);
    } else {
      throw "statusCode Error : ${r.statusCode}";
    }
  }

  static StringBuffer readArchive(String savePath) {
    final inputStream = InputFileStream(savePath);
    final output = GZipDecoder().decodeBytes(inputStream.toUint8List());
    final archive = TarDecoder().decodeBytes(output);
    StringBuffer globalIni = StringBuffer("");
    for (var element in archive.files) {
      if (element.name.contains("global.ini")) {
        if (element.rawContent == null) continue;
        final stringContent = utf8.decode(element.rawContent!.readBytes());
        for (var value in (stringContent).split("\n")) {
          final tv = value.trim();
          if (tv.isNotEmpty) globalIni.writeln(value);
        }
      }
    }
    archive.clear();
    return globalIni;
  }

  String? getScInstallPath() {
    return ref.read(homeUIModelProvider).scInstalledPath;
  }

  void selectLang(String v) async {
    state = state.copyWith(
      selectedLanguage: v,
      communityInputMethodLanguageData: null,
    );
    _loadData();
    final appConfBox = await AppHive.openBox("app_conf");
    await appConfBox.put("localization_selectedLanguage", v);
  }

  VoidCallback? onBack(BuildContext context) {
    if (state.workingVersion.isNotEmpty) return null;
    return () {
      Navigator.pop(context);
    };
  }

  VoidCallback? doRefresh() {
    if (state.workingVersion.isNotEmpty) return null;
    return () {
      state = state.copyWith(apiLocalizationData: null);
      _loadData();
    };
  }

  Future<void> _updateStatus() async {
    final iniPath =
        "${_scDataDir.absolute.path}\\Localization\\${state.selectedLanguage}\\global.ini"
            .platformPath;
    final patchStatus = MapEntry(
      await _getLangCfgEnableLang(lang: state.selectedLanguage!),
      await _getInstalledIniVersion(iniPath),
    );
    final isInstalledAdvanced = await _checkAdvancedStatus(iniPath);
    final installedCommunityInputMethodSupportVersion =
        await getInstalledCommunityInputMethodSupportVersion(iniPath);
    final installedLocalizationExtensions =
        await getInstalledLocalizationExtensions(iniPath);

    dPrint(
      "_updateStatus updateStatus: $patchStatus , isInstalledAdvanced: $isInstalledAdvanced ,installedCommunityInputMethodSupportVersion: $installedCommunityInputMethodSupportVersion, installedLocalizationExtensions: $installedLocalizationExtensions",
    );
    if (_isDisposed) return;
    state = state.copyWith(
      patchStatus: patchStatus,
      isInstalledAdvanced: isInstalledAdvanced,
      installedCommunityInputMethodSupportVersion:
          installedCommunityInputMethodSupportVersion,
      installedLocalizationExtensions: installedLocalizationExtensions,
    );
  }

  Future<String?> getInstalledCommunityInputMethodSupportVersion(
    String path,
  ) async {
    final iniFile = File(path);
    if (!await iniFile.exists()) {
      return null;
    }
    final iniStringSplit = (await iniFile.readAsString()).split("\n");
    for (var i = iniStringSplit.length - 1; i > 0; i--) {
      if (iniStringSplit[i].contains(
        "_starcitizen_doctor_localization_community_input_method_version=",
      )) {
        final v = iniStringSplit[i].trim().split(
          "_starcitizen_doctor_localization_community_input_method_version=",
        )[1];
        return v;
      }
    }
    return null;
  }

  Future<bool> _checkAdvancedStatus(String path) async {
    final iniFile = File(path);
    if (!await iniFile.exists()) {
      return false;
    }
    final iniString = (await iniFile.readAsString());
    return iniString.contains("_starcitizen_doctor_localization_advanced=true");
  }

  Future<Map<String, String>> getInstalledLocalizationExtensions(
    String path,
  ) async {
    final iniFile = File(path);
    if (!await iniFile.exists()) {
      return {};
    }
    final iniStringSplit = (await iniFile.readAsString()).split("\n");
    final extensions = <String, String>{};

    for (var line in iniStringSplit) {
      final trimmedLine = line.trim();

      // 新格式解析：_starcitizen_doctor_localization_extensions_xxx=version
      if (trimmedLine.startsWith(
            "_starcitizen_doctor_localization_extensions_",
          ) &&
          !trimmedLine.startsWith(
            "_starcitizen_doctor_localization_extensions=",
          )) {
        final idx = trimmedLine.indexOf("=");
        if (idx > 0) {
          final key = trimmedLine.substring(0, idx);
          final value = trimmedLine.substring(idx + 1);
          // 提取文件名：去掉前缀
          final fileName = key.replaceFirst(
            "_starcitizen_doctor_localization_extensions_",
            "",
          );
          extensions[fileName] = value;
        }
      }

      // 兼容旧格式解析：_starcitizen_doctor_localization_extensions=file1,file2
      if (trimmedLine.startsWith(
        "_starcitizen_doctor_localization_extensions=",
      )) {
        final v = trimmedLine.split(
          "_starcitizen_doctor_localization_extensions=",
        )[1];
        final files = v.split(',').where((e) => e.isNotEmpty).toList();
        for (var file in files) {
          // 旧格式没有版本号，使用空字符串标记
          extensions[file] = "";
        }
      }
    }

    return extensions;
  }

  Future<bool> _getLangCfgEnableLang({
    String lang = "",
    String gamePath = "",
  }) async {
    if (gamePath.isEmpty) {
      gamePath = _scInstallPath;
    }
    final cfgFile = File(
      "${_scDataDir.absolute.path}\\system.cfg".platformPath,
    );
    if (!await cfgFile.exists()) return false;
    final str = (await cfgFile.readAsString()).replaceAll(" ", "");
    return str.contains("sys_languages=$lang") &&
        str.contains("g_language=$lang") &&
        str.contains("g_languageAudio=english");
  }

  static Future<String> _getInstalledIniVersion(String iniPath) async {
    final iniFile = File(iniPath);
    if (!await iniFile.exists()) {
      return S.current.home_action_info_game_built_in;
    }
    final iniStringSplit = (await iniFile.readAsString()).split("\n");
    for (var i = iniStringSplit.length - 1; i > 0; i--) {
      if (iniStringSplit[i].contains(
        "_starcitizen_doctor_localization_version=",
      )) {
        final v = iniStringSplit[i].trim().split(
          "_starcitizen_doctor_localization_version=",
        )[1];
        return v;
      }
    }
    return S.current.localization_info_custom_files;
  }

  Future<List<String>> checkLangUpdate({bool skipReload = false}) async {
    if (_scInstallPath == "not_install") {
      return [];
    }
    if (!skipReload || (state.apiLocalizationData?.isEmpty ?? true)) {
      await _init();
    }

    final homeState = ref.read(homeUIModelProvider);
    if (homeState.scInstallPaths.isEmpty) return [];

    List<String> updates = [];

    for (var scInstallPath in homeState.scInstallPaths) {
      // 读取游戏安装文件夹
      final scDataDir = Directory(
        "$scInstallPath\\data\\Localization".platformPath,
      );
      // 扫描目录确认已安装的语言
      final dirList = await scDataDir.list().toList();
      for (var element in dirList) {
        for (var lang in languageSupport.keys) {
          if (element.path.contains(lang) &&
              await _getLangCfgEnableLang(
                lang: lang,
                gamePath: scInstallPath,
              )) {
            final installedVersion = await _getInstalledIniVersion(
              "${element.path}\\global.ini".platformPath,
            );
            if (installedVersion == S.current.home_action_info_game_built_in ||
                installedVersion == S.current.localization_info_custom_files) {
              continue;
            }
            final curData = _allVersionLocalizationData[lang];
            dPrint("check Localization update $scInstallPath");
            // The list failed to load; that says nothing about updates.
            if (curData == null) continue;
            if (!curData.keys.contains(installedVersion)) {
              // has update
              for (var channel in AppConf.gameChannels) {
                if (scInstallPath.contains(channel)) {
                  dPrint("check Localization update: has update -> $channel");
                  updates.add(channel);
                }
              }
            } else {
              dPrint("check Localization update: up to date");
            }
          }
        }
      }
    }
    await checkCommunityInputMethodUpdate();
    return updates;
  }

  Future<void> checkCommunityInputMethodUpdate() async {
    final cloudVersion = state.communityInputMethodLanguageData?.version;
    final localVersion = state.installedCommunityInputMethodSupportVersion;
    if (cloudVersion == null || localVersion == null) return;
    if (localVersion != cloudVersion) {
      // 版本不一致，自动检查更新
      final (localIniString, versioName) =
          await getIniContentWithoutCommunityInputMethodSupportData();
      if (localIniString.trim().isEmpty) {
        dPrint(
          "[InputMethodDialogUIModel] check update Error localIniString is empty",
        );
        return;
      }
      await installFormString(
        StringBuffer(localIniString),
        versioName,
        isEnableCommunityInputMethod: true,
      );
      await win32.sendNotify(
        summary: S.current.input_method_support_updated,
        body: S.current.input_method_support_updated_to_version(cloudVersion),
        appName: S.current.home_title_app_name,
        appId: ConstConf.win32AppId,
      );
    }
  }

  /// 拓展更新信息
  ({String file, String oldVersion, String newVersion, String name})
  _createExtensionUpdateInfo({
    required String file,
    required String oldVersion,
    required String newVersion,
    required String name,
  }) {
    return (
      file: file,
      oldVersion: oldVersion,
      newVersion: newVersion,
      name: name,
    );
  }

  /// 检查已安装的拓展是否有更新，返回有更新的拓展列表
  /// 不再自动安装，只返回更新信息供调用方处理
  Future<
    List<({String file, String oldVersion, String newVersion, String name})>
  >
  checkLocalizationExtensionUpdate() async {
    final installedExtensions = state.installedLocalizationExtensions;
    if (installedExtensions == null || installedExtensions.isEmpty) return [];

    final extensionList = state.localizationExtensionList;
    if (extensionList == null || extensionList.isEmpty) return [];

    final updates =
        <({String file, String oldVersion, String newVersion, String name})>[];
    final box = await AppHive.openBox("localization_extension_data");

    for (final entry in installedExtensions.entries) {
      final installedFile = entry.key;
      final installedVersion = entry.value;

      // 查找云端拓展信息
      final cloudExt = extensionList
          .where((e) => e.file == installedFile)
          .firstOrNull;
      if (cloudExt == null || cloudExt.version == null) continue;

      // 比较版本：如果本地版本为空（旧格式）或版本不同
      if (installedVersion.isEmpty || installedVersion != cloudExt.version) {
        dPrint(
          "[LocalizationExtension] Extension ${cloudExt.file} has update: $installedVersion -> ${cloudExt.version}",
        );
        updates.add(
          _createExtensionUpdateInfo(
            file: installedFile,
            oldVersion: installedVersion.isEmpty
                ? S.current.tools_graphics_renderer_unknown
                : installedVersion,
            newVersion: cloudExt.version!,
            name: cloudExt.name ?? installedFile,
          ),
        );

        // 更新缓存数据（但不重新安装）
        final cacheKey = "${state.selectedLanguage}_$installedFile";
        try {
          final data = await Api.getLocalizationExtensionData(cloudExt.file!);
          await box.put("${cacheKey}_data", data);
          await box.put("${cacheKey}_version", cloudExt.version);
        } catch (e) {
          dPrint(
            "[LocalizationExtension] Error updating cache for ${cloudExt.file}: $e",
          );
        }
      }
    }

    return updates;
  }

  /// 发送拓展更新通知（汇总所有更新）
  Future<void> sendExtensionUpdateNotification(
    List<({String file, String oldVersion, String newVersion, String name})>
    updates,
  ) async {
    if (updates.isEmpty) return;

    // 构建通知内容
    String body;
    if (updates.length == 1) {
      final update = updates.first;
      body = S.current.localization_extension_update_single(
        update.name,
        update.newVersion,
      );
    } else {
      // 多个拓展更新时，显示汇总列表
      final extList = updates
          .map((u) => "${u.name} (${u.newVersion})")
          .join("、");
      body = S.current.localization_extension_update_multiple(
        updates.length.toString(),
        extList,
      );
    }

    await win32.sendNotify(
      summary: S.current.localization_extension_update_available,
      body: body,
      appName: S.current.home_title_app_name,
      appId: ConstConf.win32AppId,
    );
  }

  Future<void> onChangeGameInstallPath(String value) async {
    await _loadData();
  }

  Future<void> onRemoteInsTall(
    BuildContext context,
    MapEntry<String, ScLocalizationData> item,
    LocalizationUIState state,
  ) async {
    final appBox = Hive.box("app_conf");
    bool enableCommunityInputMethod =
        state.communityInputMethodLanguageData != null;
    bool isEnableVehicleSorting =
        appBox.get("vehicle_sorting", defaultValue: false) ?? false;
    List<LocalizationExtensionItemData> selectedExtensions = [];
    bool isExtensionExpanded = false;

    // 尝试回填用户上次选择的拓展
    final savedExtensionFiles =
        appBox.get("localization_extensions", defaultValue: <String>[]) as List;
    if (savedExtensionFiles.isNotEmpty &&
        state.localizationExtensionList != null) {
      for (final ext in state.localizationExtensionList!) {
        if (savedExtensionFiles.contains(ext.file)) {
          selectedExtensions.add(ext);
        }
      }
      if (selectedExtensions.isNotEmpty) {
        isExtensionExpanded = true;
      }
    }
    if (!context.mounted) return;
    final userOK = await showConfirmDialogs(
      context,
      "${item.value.info}",
      StatefulBuilder(
        builder:
            (
              BuildContext context,
              void Function(void Function()) setDialogState,
            ) {
              return Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Column(
                    mainAxisSize: MainAxisSize.min,
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(
                        S.current.localization_info_version_number(
                          item.value.versionName ?? "",
                        ),
                        style: TextStyle(
                          color: Colors.white.withValues(alpha: .6),
                        ),
                      ),
                      const SizedBox(height: 4),
                      Text(
                        S.current.localization_info_channel(
                          item.value.gameChannel ?? "",
                        ),
                        style: TextStyle(
                          color: Colors.white.withValues(alpha: .6),
                        ),
                      ),
                      const SizedBox(height: 4),
                      Text(
                        S.current.localization_info_update_time(
                          item.value.updateAt ?? "",
                        ),
                        style: TextStyle(
                          color: Colors.white.withValues(alpha: .6),
                        ),
                      ),
                      const SizedBox(height: 12),
                    ],
                  ),
                  const SizedBox(height: 12),
                  Container(
                    decoration: BoxDecoration(
                      color: FluentTheme.of(context).cardColor,
                      borderRadius: BorderRadius.circular(7),
                    ),
                    padding: const EdgeInsets.all(12),
                    child: Row(
                      children: [
                        Expanded(
                          child: SelectionArea(
                            child: Text(
                              item.value.note ??
                                  S.current.home_localization_msg_no_note,
                              style: const TextStyle(fontSize: 15),
                            ),
                          ),
                        ),
                      ],
                    ),
                  ),
                  const SizedBox(height: 12),
                  LocalizationInstallOptionsPanel.buildForStatefulBuilder(
                    context: context,
                    enableCommunityInputMethod: enableCommunityInputMethod,
                    hasCommunityInputMethodData:
                        state.communityInputMethodLanguageData != null,
                    isEnableVehicleSorting: isEnableVehicleSorting,
                    availableExtensions: state.localizationExtensionList,
                    selectedExtensions: selectedExtensions,
                    isExtensionExpanded: isExtensionExpanded,
                    setState: setDialogState,
                    onEnableCommunityInputMethodChanged: (v) {
                      enableCommunityInputMethod = v;
                    },
                    onEnableVehicleSortingChanged: (v) {
                      isEnableVehicleSorting = v;
                    },
                    onExtensionExpandedChanged: (v) {
                      isExtensionExpanded = v;
                    },
                  ),
                ],
              );
            },
      ),
      confirm: S.current.localization_action_install,
      cancel: S.current.home_action_cancel,
      constraints: BoxConstraints(
        maxWidth: MediaQuery.of(context).size.width * .45,
      ),
    );
    if (userOK) {
      rememberInstallOptions(
        vehicleSorting: isEnableVehicleSorting,
        extensions: selectedExtensions,
      );
      if (!context.mounted) return;
      dPrint(
        "doRemoteInstall ${item.value} $enableCommunityInputMethod $selectedExtensions",
      );
      await doRemoteInstall(
        context,
        item.value,
        isEnableCommunityInputMethod: enableCommunityInputMethod,
        isEnableVehicleSorting: isEnableVehicleSorting,
        extensions: selectedExtensions.isNotEmpty ? selectedExtensions : null,
      );
    }
  }

  static const _downloadTimeout = Duration(minutes: 3);

  /// Remembers the options chosen for an install, for the next install
  /// dialog. Best effort and not awaited: a failing database write used to
  /// abort the install before it showed any progress.
  static void rememberInstallOptions({
    required bool vehicleSorting,
    required List<LocalizationExtensionItemData> extensions,
  }) {
    Future(() async {
      final appBox = Hive.box("app_conf");
      await appBox.put("vehicle_sorting", vehicleSorting);
      await appBox.put(
        "localization_extensions",
        extensions.map((e) => e.file).toList(),
      );
    }).catchError((Object e, StackTrace s) {
      dPrint("rememberInstallOptions failed: $e\n$s");
    });
  }

  Future<void> checkReinstall(BuildContext context) async {
    final installedVersion = state.patchStatus?.value;
    if (installedVersion == null) return;
    final curData = state.apiLocalizationData;
    if (curData == null) return;
    if (curData.keys.contains(installedVersion)) {
      final data = curData[installedVersion];
      if (data != null) {
        await onRemoteInsTall(context, MapEntry(installedVersion, data), state);
      }
    }
  }
}
