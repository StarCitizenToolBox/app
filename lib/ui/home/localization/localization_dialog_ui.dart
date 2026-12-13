import 'package:fluent_ui/fluent_ui.dart';
import 'package:flutter_hooks/flutter_hooks.dart';
import 'package:flutter_staggered_grid_view/flutter_staggered_grid_view.dart';
import 'package:flutter_tilt/flutter_tilt.dart';
import 'package:go_router/go_router.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:starcitizen_doctor/data/localization_extension_api_data.dart';
import 'package:starcitizen_doctor/data/sc_localization_data.dart';
import 'package:starcitizen_doctor/ui/tools/tools_ui_model.dart';
import 'package:starcitizen_doctor/widgets/widgets.dart';

import 'localization_form_file_dialog_ui.dart';
import 'localization_ui_model.dart';

class LocalizationDialogUI extends HookConsumerWidget {
  const LocalizationDialogUI({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final state = ref.watch(localizationUIModelProvider);
    final model = ref.read(localizationUIModelProvider.notifier);
    // final curInstallInfo = state.apiLocalizationData?[state.patchStatus?.value];

    useEffect(() {
      addPostFrameCallback(() {
        model.checkUserCfg(context);
      });
      return null;
    }, []);

    return ContentDialog(
      title: makeTitle(context, model, state),
      constraints: BoxConstraints(
        maxWidth: MediaQuery.of(context).size.width * .7,
        minHeight: MediaQuery.of(context).size.height * .9,
      ),
      content: Padding(
        padding: const EdgeInsets.only(left: 12, right: 12, top: 12),
        child: SingleChildScrollView(
          child: Column(
            children: [
              AnimatedSize(
                duration: const Duration(milliseconds: 130),
                child:
                    state.patchStatus?.key == true &&
                        state.patchStatus?.value ==
                            S.current.home_action_info_game_built_in
                    ? Padding(
                        padding: const EdgeInsets.only(bottom: 12),
                        child: InfoBar(
                          title: Text(S.current.home_action_info_warning),
                          content: Text(
                            S
                                .current
                                .localization_info_machine_translation_warning,
                          ),
                          severity: InfoBarSeverity.info,
                          style: InfoBarThemeData(
                            decoration: (severity) {
                              return const BoxDecoration(
                                color: Color.fromRGBO(155, 7, 7, 1.0),
                              );
                            },
                            iconColor: (severity) {
                              return Colors.white;
                            },
                          ),
                        ),
                      )
                    : SizedBox(width: MediaQuery.of(context).size.width),
              ),
              makeToolsListContainer(context, model, state),
              makeListContainer(S.current.localization_info_translation, [
                if (state.patchStatus == null)
                  makeLoading(context)
                else ...[
                  const SizedBox(height: 6),
                  Row(
                    children: [
                      Center(
                        child: Text(
                          S.current.localization_info_enabled(
                            LocalizationUIModel.languageSupport[state
                                    .selectedLanguage] ??
                                "",
                          ),
                        ),
                      ),
                      const Spacer(),
                      ToggleSwitch(
                        checked: state.patchStatus?.key == true,
                        onChanged: model.updateLangCfg,
                      ),
                    ],
                  ),
                  const SizedBox(height: 12),
                  Row(
                    children: [
                      Expanded(
                        child: Row(
                          children: [
                            Text(
                              S.current.localization_info_installed_version(
                                "${state.patchStatus?.value ?? ""} ${(state.isInstalledAdvanced ?? false) ? S.current.home_localization_msg_version_advanced : ""}",
                              ),
                            ),
                            SizedBox(width: 24),
                            if (state
                                    .installedCommunityInputMethodSupportVersion !=
                                null)
                              Text(
                                S.current
                                    .input_method_community_input_method_support_version(
                                      state.installedCommunityInputMethodSupportVersion ??
                                          "?",
                                    ),
                              ),
                            SizedBox(width: 24),
                            if (state.installedLocalizationExtensions != null &&
                                state
                                    .installedLocalizationExtensions!
                                    .isNotEmpty)
                              Text(S.current.localization_extension_installed),
                          ],
                        ),
                      ),
                      if (state.patchStatus?.value !=
                          S.current.home_action_info_game_built_in)
                        Row(
                          children: [
                            Button(
                              onPressed: model.goFeedback,
                              child: Padding(
                                padding: const EdgeInsets.all(4),
                                child: Row(
                                  children: [
                                    const Icon(FluentIcons.feedback),
                                    const SizedBox(width: 6),
                                    Text(
                                      S
                                          .current
                                          .localization_action_translation_feedback,
                                    ),
                                  ],
                                ),
                              ),
                            ),
                            const SizedBox(width: 16),
                            Button(
                              onPressed: model.doDelIniFile(),
                              child: Padding(
                                padding: const EdgeInsets.all(4),
                                child: Row(
                                  children: [
                                    const Icon(FluentIcons.delete),
                                    const SizedBox(width: 6),
                                    Text(
                                      S
                                          .current
                                          .localization_action_uninstall_translation,
                                    ),
                                  ],
                                ),
                              ),
                            ),
                          ],
                        ),
                    ],
                  ),
                  const SizedBox(height: 12),
                  Container(
                    color: Colors.white.withValues(alpha: .1),
                    height: 1,
                  ),
                  const SizedBox(height: 12),
                  if (state.apiLocalizationLoadError != null)
                    Center(
                      child: Text(
                        S.current.localization_info_list_load_failed(
                          state.apiLocalizationLoadError!,
                        ),
                        textAlign: TextAlign.center,
                        style: TextStyle(fontSize: 13, color: Colors.red),
                      ),
                    )
                  else if (state.apiLocalizationData == null)
                    makeLoading(context)
                  else if (state.apiLocalizationData!.isEmpty)
                    Center(
                      child: Text(
                        S.current.localization_info_no_translation_available,
                        style: TextStyle(
                          fontSize: 13,
                          color: Colors.white.withValues(alpha: .8),
                        ),
                      ),
                    )
                  else
                    AlignedGridView.count(
                      crossAxisCount: 2,
                      crossAxisSpacing: 12,
                      mainAxisSpacing: 12,
                      itemBuilder: (BuildContext context, int index) {
                        final item = state.apiLocalizationData!.entries
                            .elementAt(index);
                        return makeRemoteList(
                          context,
                          model,
                          item,
                          state,
                          index,
                        );
                      },
                      shrinkWrap: true,
                      physics: const NeverScrollableScrollPhysics(),
                      itemCount: state.apiLocalizationData?.length ?? 0,
                    ),
                ],
              ], context),
            ],
          ),
        ),
      ),
    );
  }

  Widget makeRemoteList(
    BuildContext context,
    LocalizationUIModel model,
    MapEntry<String, ScLocalizationData> item,
    LocalizationUIState state,
    int index,
  ) {
    final isWorking = state.workingVersion.isNotEmpty;
    final isMineWorking = state.workingVersion == item.key;
    final isInstalled =
        state.patchStatus?.value == item.key ||
        state.patchStatus?.value == item.value.versionName;
    final isItemEnabled = ((item.value.enable ?? false));
    final tapDisabled = isWorking || !isItemEnabled || isMineWorking;
    return GridItemAnimator(
      index: index,
      child: HoverTilt(
        shadowConfig: const ShadowBaseConfig(maxIntensity: .3),
        borderRadius: BorderRadius.circular(7),
        disable: tapDisabled,
        child: MouseRegion(
          cursor: tapDisabled
              ? SystemMouseCursors.basic
              : SystemMouseCursors.click,
          child: GestureDetector(
            onTap: tapDisabled
                ? null
                : () async {
                    await model.onRemoteInsTall(context, item, state);
                  },
            child: _LocalizationItemCard(
              item: item,
              isInstalled: isInstalled,
              isItemEnabled: isItemEnabled,
              isMineWorking: isMineWorking,
              tapDisabled: tapDisabled,
            ),
          ),
        ),
      ),
    );
  }

  Widget makeListContainer(
    String title,
    List<Widget> children,
    BuildContext context, {
    List<Widget> actions = const [],
    bool gridViewMode = false,
    int gridViewCrossAxisCount = 2,
  }) {
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: AnimatedSize(
        duration: const Duration(milliseconds: 130),
        child: Container(
          decoration: BoxDecoration(
            color: FluentTheme.of(context).cardColor,
            borderRadius: BorderRadius.circular(7),
          ),
          child: Padding(
            padding: const EdgeInsets.only(
              top: 12,
              bottom: 12,
              left: 24,
              right: 24,
            ),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Row(
                  children: [
                    Text(title, style: const TextStyle(fontSize: 22)),
                    const Spacer(),
                    if (actions.isNotEmpty) ...actions,
                  ],
                ),
                const SizedBox(height: 6),
                Container(color: Colors.white.withValues(alpha: .1), height: 1),
                const SizedBox(height: 12),
                if (gridViewMode)
                  AlignedGridView.count(
                    crossAxisCount: gridViewCrossAxisCount,
                    crossAxisSpacing: 12,
                    mainAxisSpacing: 12,
                    itemBuilder: (BuildContext context, int index) {
                      return children[index];
                    },
                    shrinkWrap: true,
                    physics: const NeverScrollableScrollPhysics(),
                    itemCount: children.length,
                  )
                else
                  ...children,
              ],
            ),
          ),
        ),
      ),
    );
  }

  Widget makeTitle(
    BuildContext context,
    LocalizationUIModel model,
    LocalizationUIState state,
  ) {
    return Row(
      children: [
        IconButton(
          icon: const Icon(FluentIcons.back, size: 22),
          onPressed: model.onBack(context),
        ),
        const SizedBox(width: 12),
        Text(S.current.home_action_localization_management),
        const SizedBox(width: 24),
        Expanded(
          child: Text(
            "${model.getScInstallPath()}",
            style: const TextStyle(fontSize: 13),
            maxLines: 1,
            overflow: TextOverflow.ellipsis,
          ),
        ),
        SizedBox(width: 24),
        SizedBox(
          height: 40,
          child: Row(
            children: [
              Text(
                S.current.localization_info_language,
                style: const TextStyle(fontSize: 16),
              ),
              const SizedBox(width: 12),
              ComboBox<String>(
                value: state.selectedLanguage,
                items: [
                  for (final lang
                      in LocalizationUIModel.languageSupport.entries)
                    ComboBoxItem(value: lang.key, child: Text(lang.value)),
                ],
                onChanged: state.workingVersion.isNotEmpty
                    ? null
                    : (v) {
                        if (v == null) return;
                        model.selectLang(v);
                      },
              ),
            ],
          ),
        ),
        const SizedBox(width: 12),
        Button(
          onPressed: model.doRefresh(),
          child: const Padding(
            padding: EdgeInsets.all(6),
            child: Icon(FluentIcons.refresh),
          ),
        ),
      ],
    );
  }

  Widget makeToolsListContainer(
    BuildContext context,
    LocalizationUIModel model,
    LocalizationUIState state,
  ) {
    final toolsMenu = {
      "launcher_mod": (
        const Icon(FluentIcons.c_plus_plus, size: 24),
        (S.current.home_localization_action_rsi_launcher_localization),
      ),
      "advanced": (
        const Icon(FluentIcons.queue_advanced, size: 24),
        (S.current.home_localization_action_advanced),
      ),
      "custom_files": (
        const Icon(FluentIcons.custom_activity, size: 24),
        (S.current.home_localization_action_install_customize),
      ),
    };

    final enableTap = state.workingVersion.isEmpty;

    return makeListContainer(
      S.current.home_localization_title_localization_tools,
      [
        for (final item in toolsMenu.entries)
          HoverTilt(
            disable: !enableTap,
            shadowConfig: const ShadowBaseConfig(maxIntensity: .3),
            borderRadius: BorderRadius.circular(7),
            child: GestureDetector(
              onTap: enableTap
                  ? () async {
                      switch (item.key) {
                        case "launcher_mod":
                          ToolsUIModel.rsiEnhance(context);
                          break;
                        case "advanced":
                          context.push("/index/advanced_localization");
                          break;
                        case "custom_files":
                          final sb =
                              await showDialog<
                                LocalizationFromFileDialogResult
                              >(
                                context: context,
                                builder: (BuildContext context) =>
                                    const LocalizationFromFileDialogUI(),
                              );
                          if (sb != null) {
                            if (!context.mounted) return;
                            final extensions = sb.$3
                                .whereType<LocalizationExtensionItemData>()
                                .toList();
                            try {
                              await model.installFormString(
                                sb.$1,
                                S.current.localization_info_custom_files,
                                isEnableCommunityInputMethod: sb.$2,
                                extensions: extensions.isNotEmpty
                                    ? extensions
                                    : null,
                                context: context,
                              );
                            } catch (e, s) {
                              if (!context.mounted) return;
                              await showErrorWithDatabaseRepair(
                                context,
                                e,
                                s,
                                message: S.current
                                    .localization_info_installation_error(e),
                              );
                            }
                          }
                          break;
                      }
                    }
                  : null,
              child: Container(
                decoration: BoxDecoration(
                  color: FluentTheme.of(context).cardColor,
                  borderRadius: BorderRadius.circular(7),
                ),
                padding: const EdgeInsets.all(12),
                child: Row(
                  children: [
                    item.value.$1,
                    const SizedBox(width: 12),
                    Text(item.value.$2),
                    const SizedBox(width: 12),
                    const Spacer(),
                    Icon(
                      FluentIcons.chevron_right,
                      size: 14,
                      color: Colors.white.withValues(alpha: .6),
                    ),
                  ],
                ),
              ),
            ),
          ),
      ],
      context,
      gridViewMode: true,
      gridViewCrossAxisCount: 3,
    );
  }
}

/// 汉化项目卡片组件，支持悬浮显示重新安装
class _LocalizationItemCard extends StatefulWidget {
  final MapEntry<String, ScLocalizationData> item;
  final bool isInstalled;
  final bool isItemEnabled;
  final bool isMineWorking;
  final bool tapDisabled;

  const _LocalizationItemCard({
    required this.item,
    required this.isInstalled,
    required this.isItemEnabled,
    required this.isMineWorking,
    required this.tapDisabled,
  });

  @override
  State<_LocalizationItemCard> createState() => _LocalizationItemCardState();
}

class _LocalizationItemCardState extends State<_LocalizationItemCard> {
  bool _isHovering = false;

  @override
  Widget build(BuildContext context) {
    return MouseRegion(
      onEnter: (_) => setState(() => _isHovering = true),
      onExit: (_) => setState(() => _isHovering = false),
      child: Container(
        padding: const EdgeInsets.all(12),
        decoration: BoxDecoration(
          color: Colors.white.withValues(alpha: widget.tapDisabled ? .03 : .05),
          borderRadius: BorderRadius.circular(7),
        ),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(
                        "${widget.item.value.info}",
                        style: const TextStyle(fontSize: 19),
                      ),
                      const SizedBox(height: 4),
                      Text(
                        S.current.localization_info_version_number(
                          widget.item.value.versionName ?? "",
                        ),
                        style: TextStyle(
                          color: Colors.white.withValues(alpha: .6),
                        ),
                      ),
                      const SizedBox(height: 4),
                      Text(
                        S.current.localization_info_channel(
                          widget.item.value.gameChannel ?? "",
                        ),
                        style: TextStyle(
                          color: Colors.white.withValues(alpha: .6),
                        ),
                      ),
                      const SizedBox(height: 4),
                      Text(
                        S.current.localization_info_update_time(
                          widget.item.value.updateAt ?? "",
                        ),
                        style: TextStyle(
                          color: Colors.white.withValues(alpha: .6),
                        ),
                      ),
                    ],
                  ),
                ),
                if (widget.isMineWorking)
                  const Padding(
                    padding: EdgeInsets.only(right: 12),
                    child: ProgressRing(),
                  )
                else ...[
                  Icon(
                    _getIcon(),
                    color: widget.isInstalled
                        ? Colors.white
                        : Colors.white.withValues(alpha: .8),
                    size: 18,
                  ),
                  const SizedBox(width: 6),
                  Text(
                    _getStatusText(),
                    style: TextStyle(
                      color: widget.isInstalled
                          ? Colors.white
                          : Colors.white.withValues(alpha: .8),
                      fontWeight: widget.isInstalled
                          ? FontWeight.bold
                          : FontWeight.normal,
                    ),
                  ),
                  const SizedBox(width: 6),
                  if (!widget.isInstalled && widget.isItemEnabled)
                    Icon(
                      FluentIcons.chevron_right,
                      size: 14,
                      color: Colors.white.withValues(alpha: .6),
                    ),
                ],
              ],
            ),
            if (widget.item.value.note != null) ...[
              const SizedBox(height: 6),
              Text(
                "${widget.item.value.note}",
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: TextStyle(
                  color: Colors.white.withValues(alpha: .4),
                  fontSize: 13,
                ),
              ),
            ],
          ],
        ),
      ),
    );
  }

  String _getStatusText() {
    if (widget.isInstalled) {
      // 悬浮时显示重新安装
      if (_isHovering && !widget.tapDisabled) {
        return S.current.localization_action_reinstall;
      }
      return S.current.localization_info_installed;
    }
    if (widget.isItemEnabled) {
      return S.current.localization_action_install;
    }
    return S.current.localization_info_unavailable;
  }

  IconData _getIcon() {
    if (widget.isInstalled) {
      // 悬浮时显示刷新图标
      if (_isHovering && !widget.tapDisabled) {
        return FluentIcons.sync;
      }
      return FluentIcons.check_mark;
    }
    if (widget.isItemEnabled) {
      return FluentIcons.download;
    }
    return FluentIcons.disable_updates;
  }
}
