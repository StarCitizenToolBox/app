import 'package:flutter_test/flutter_test.dart';
import 'package:starcitizen_doctor/data/sc_localization_data.dart';
import 'package:starcitizen_doctor/ui/home/localization/localization_channel_policy.dart';

ScLocalizationData entry(
  String versionName,
  String channel,
  String updateAt, {
  String? info,
  String? typeId,
  bool enable = true,
}) => ScLocalizationData(
  enable: enable,
  versionName: versionName,
  gameChannel: channel,
  updateAt: updateAt,
  info: info ?? versionName,
  typeId: typeId,
);

/// The offered list is exactly [expected] (versionName -> channel), and each
/// key maps to the entry with that versionName.
void expectOffered(
  Map<String, ScLocalizationData> actual,
  Map<String, String> expected,
) {
  expect(actual.keys.toSet(), expected.keys.toSet());
  for (final MapEntry(key: name, value: channel) in expected.entries) {
    expect(actual[name]!.versionName, name);
    expect(actual[name]!.gameChannel, channel);
  }
}

void main() {
  group('LocalizationVersionInfo.parse', () {
    test('splits version, channel and type', () {
      final i = LocalizationVersionInfo.parse('4.10.3(PU)_CN_SEARCH_V0.2')!;
      expect(i.gameVersion, '4.10.3');
      expect(i.channel, 'PU');
      expect(i.typeId, 'CN_SEARCH');
      expect(
        LocalizationVersionInfo.parse('5.0(PTU)_CNRSUI_V3')!.typeId,
        'CNRSUI',
      );
      expect(LocalizationVersionInfo.parse('3.21.1(PU)_CNE_V2')!.typeId, 'CNE');
    });

    test('returns null for names it does not understand', () {
      expect(LocalizationVersionInfo.parse(null), isNull);
      expect(LocalizationVersionInfo.parse(''), isNull);
      expect(LocalizationVersionInfo.parse('custom'), isNull);
    });
  });

  test('compareGameVersion is numeric', () {
    expect(compareGameVersion('4.10.3', '4.9'), greaterThan(0));
    expect(compareGameVersion('4.10.3', '5.0'), lessThan(0));
    expect(compareGameVersion('5.0', '5.0.0'), 0);
  });

  group('selectPTULocalizations', () {
    test('no PU match: PTU entry is kept instead of throwing', () {
      final r = selectPTULocalizations([
        entry(
          '4.10.3(PU)_CN_V0.2',
          'PU',
          '2026-11-23 21:55',
          info: '简中全汉化（临时版）',
        ),
        entry('5.0(PTU)_CN_V1', 'PTU', '2026-11-13 11:23', info: '简中全汉化'),
        entry('5.0(PTU)_NEWTYPE_V1', 'PTU', '2026-11-13 11:23'),
      ]);
      expectOffered(r, {'5.0(PTU)_CN_V1': 'PTU', '5.0(PTU)_NEWTYPE_V1': 'PTU'});
    });

    test(
      'older-version PU never replaces newer PTU, even if updated later',
      () {
        final r = selectPTULocalizations([
          entry('4.10.3(PU)_CN_V0.2', 'PU', '2026-11-23 21:55'),
          entry('5.0(PTU)_CN_V1', 'PTU', '2026-11-13 11:23'),
        ]);
        expectOffered(r, {'5.0(PTU)_CN_V1': 'PTU'});
      },
    );

    test(
      'newer-version PU replaces older PTU, keyed by its own versionName',
      () {
        final r = selectPTULocalizations([
          entry('4.10.0(PU)_TW_V1', 'PU', '2026-08-27 14:13'),
          entry('4.8.0(PTU)_TW_V2', 'PTU', '2026-05-22 19:28'),
        ]);
        expectOffered(r, {'4.10.0(PU)_TW_V1': 'PU'});
      },
    );

    test('same game version: the later update wins', () {
      final newerPU = selectPTULocalizations([
        entry('5.0(PU)_CNE_V2', 'PU', '2026-12-01 10:00'),
        entry('5.0(PTU)_CNE_V1', 'PTU', '2026-11-13 11:23'),
      ]);
      expectOffered(newerPU, {'5.0(PU)_CNE_V2': 'PU'});

      final newerPTU = selectPTULocalizations([
        entry('5.0(PU)_CNE_V2', 'PU', '2026-11-01 10:00'),
        entry('5.0(PTU)_CNE_V1', 'PTU', '2026-11-13 11:23'),
      ]);
      expectOffered(newerPTU, {'5.0(PTU)_CNE_V1': 'PTU'});
    });

    test('matching ignores display names', () {
      final r = selectPTULocalizations([
        entry(
          '5.1(PU)_CN_V1',
          'PU',
          '2026-12-01 10:00',
          info: '[汉化组] 简中全汉化（临时版）',
        ),
        entry('5.0(PTU)_CN_V1', 'PTU', '2026-11-13 11:23', info: '[汉化组] 简中全汉化'),
      ]);
      expectOffered(r, {'5.1(PU)_CN_V1': 'PU'});
    });

    test('explicit type_id overrides the parsed type', () {
      final r = selectPTULocalizations([
        entry('5.1(PU)_CN_FULL_V1', 'PU', '2026-12-01 10:00', typeId: 'CN'),
        entry('5.0(PTU)_CN_V1', 'PTU', '2026-11-13 11:23'),
      ]);
      expectOffered(r, {'5.1(PU)_CN_FULL_V1': 'PU'});
    });

    test('a disabled PU entry never replaces an enabled PTU one', () {
      final r = selectPTULocalizations([
        entry('5.1(PU)_CN_V1', 'PU', '2026-12-01 10:00', enable: false),
        entry('5.0(PTU)_CN_V1', 'PTU', '2026-11-13 11:23'),
      ]);
      expectOffered(r, {'5.0(PTU)_CN_V1': 'PTU'});
    });

    test('a disabled PU does not hide an enabled PU of the same type', () {
      final r = selectPTULocalizations([
        entry('5.2(PU)_CN_V1', 'PU', '2026-12-05 10:00', enable: false),
        entry('5.1(PU)_CN_V1', 'PU', '2026-12-01 10:00'),
        entry('5.0(PTU)_CN_V1', 'PTU', '2026-11-13 11:23'),
      ]);
      expectOffered(r, {'5.1(PU)_CN_V1': 'PU'});
    });

    test('LIVE shows PU entries only', () {
      final r = selectPULocalizations([
        entry('4.10.3(PU)_CN_V0.2', 'PU', '2026-11-23 21:55'),
        entry('5.0(PTU)_CN_V1', 'PTU', '2026-11-13 11:23'),
      ]);
      expectOffered(r, {'4.10.3(PU)_CN_V0.2': 'PU'});
    });
  });
}
