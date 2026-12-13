import 'package:starcitizen_doctor/data/sc_localization_data.dart';

/// The parts of a localization versionName such as `5.0(PTU)_CN_SEARCH_V1`:
/// game version `5.0`, channel `PTU`, type `CN_SEARCH`.
class LocalizationVersionInfo {
  const LocalizationVersionInfo({
    required this.gameVersion,
    required this.channel,
    required this.typeId,
  });

  final String gameVersion;
  final String channel;
  final String typeId;

  static final _pattern = RegExp(
    r'^(\d+(?:\.\d+)*)\(([A-Za-z]+)\)_(.+)_V[\d.]+$',
  );

  static LocalizationVersionInfo? parse(String? versionName) {
    final m = _pattern.firstMatch(versionName?.trim() ?? "");
    if (m == null) return null;
    return LocalizationVersionInfo(
      gameVersion: m.group(1)!,
      channel: m.group(2)!,
      typeId: m.group(3)!,
    );
  }
}

/// Compares dotted game versions numerically: 4.10.3 > 4.9, 5.0 == 5.0.0.
int compareGameVersion(String a, String b) {
  final pa = a.split('.').map((e) => int.tryParse(e) ?? 0).toList();
  final pb = b.split('.').map((e) => int.tryParse(e) ?? 0).toList();
  final len = pa.length > pb.length ? pa.length : pb.length;
  for (var i = 0; i < len; i++) {
    final x = i < pa.length ? pa[i] : 0;
    final y = i < pb.length ? pb[i] : 0;
    if (x != y) return x.compareTo(y);
  }
  return 0;
}

/// Stable identity of a localization across channels and game versions.
/// The API's `type_id` wins when present; otherwise it comes from versionName.
String? localizationTypeId(ScLocalizationData data) {
  final explicit = data.typeId?.trim();
  if (explicit != null && explicit.isNotEmpty) return explicit;
  return LocalizationVersionInfo.parse(data.versionName)?.typeId;
}

/// Whether [pu] should be offered instead of [ptu] (same type) to a PTU
/// install: only when it is enabled and its game version is newer, or the
/// same version and updated later. An older-version PU never replaces a newer
/// PTU, however recently it was updated.
bool shouldPreferPU(ScLocalizationData pu, ScLocalizationData ptu) {
  if (pu.enable != true) return false;
  final puInfo = LocalizationVersionInfo.parse(pu.versionName);
  final ptuInfo = LocalizationVersionInfo.parse(ptu.versionName);
  if (puInfo == null || ptuInfo == null) return false;
  final cmp = compareGameVersion(puInfo.gameVersion, ptuInfo.gameVersion);
  if (cmp != 0) return cmp > 0;
  return (pu.updateAt ?? "").compareTo(ptu.updateAt ?? "") > 0;
}

/// The list a PTU install shows: every PTU entry, each replaced by the PU
/// entry of the same type when [shouldPreferPU] says so. Keys are the
/// versionName of the entry actually offered.
Map<String, ScLocalizationData> selectPTULocalizations(
  List<ScLocalizationData> all,
) {
  final puByType = <String, ScLocalizationData>{};
  for (final e in all) {
    // A disabled PU entry cannot be installed, so it never displaces a PTU one.
    if (e.gameChannel != "PU" || e.enable != true) continue;
    final type = localizationTypeId(e);
    if (type == null) continue;
    final cur = puByType[type];
    if (cur == null || shouldPreferPU(e, cur)) puByType[type] = e;
  }

  final result = <String, ScLocalizationData>{};
  for (final ptu in all) {
    if (ptu.gameChannel != "PTU") continue;
    var chosen = ptu;
    final type = localizationTypeId(ptu);
    final pu = type == null ? null : puByType[type];
    if (pu != null && shouldPreferPU(pu, ptu)) chosen = pu;
    result[chosen.versionName ?? ""] = chosen;
  }
  return result;
}

/// The list a LIVE install shows: PU entries only.
Map<String, ScLocalizationData> selectPULocalizations(
  List<ScLocalizationData> all,
) {
  return {
    for (final e in all)
      if (e.gameChannel == "PU") e.versionName ?? "": e,
  };
}
