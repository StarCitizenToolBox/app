import 'package:flutter_test/flutter_test.dart';
import 'package:starcitizen_doctor/data/sc_localization_data.dart';
import 'package:starcitizen_doctor/ui/home/localization/localization_channel_policy.dart';

ScLocalizationData entry(
  String versionName,
  String channel,
  String updateAt, {
  String? info,
  String? typeId,
}) => ScLocalizationData(
  enable: true,
  versionName: versionName,
  gameChannel: channel,
  updateAt: updateAt,
  info: info ?? versionName,
  typeId: typeId,
);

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
      expect(r.keys, containsAll(['5.0(PTU)_CN_V1', '5.0(PTU)_NEWTYPE_V1']));
    });

    test(
      'older-version PU never replaces newer PTU, even if updated later',
      () {
        final r = selectPTULocalizations([
          entry('4.10.3(PU)_CN_V0.2', 'PU', '2026-11-23 21:55'),
          entry('5.0(PTU)_CN_V1', 'PTU', '2026-11-13 11:23'),
        ]);
        expect(r.keys, ['5.0(PTU)_CN_V1']);
        expect(r['5.0(PTU)_CN_V1']!.gameChannel, 'PTU');
      },
    );

    test(
      'newer-version PU replaces older PTU, keyed by its own versionName',
      () {
        final r = selectPTULocalizations([
          entry('4.10.0(PU)_TW_V1', 'PU', '2026-08-27 14:13'),
          entry('4.8.0(PTU)_TW_V2', 'PTU', '2026-05-22 19:28'),
        ]);
        expect(r.keys, ['4.10.0(PU)_TW_V1']);
        expect(r['4.10.0(PU)_TW_V1']!.gameChannel, 'PU');
      },
    );

    test('same game version: the later update wins', () {
      final newerPU = selectPTULocalizations([
        entry('5.0(PU)_CNE_V2', 'PU', '2026-12-01 10:00'),
        entry('5.0(PTU)_CNE_V1', 'PTU', '2026-11-13 11:23'),
      ]);
      expect(newerPU.keys, ['5.0(PU)_CNE_V2']);

      final newerPTU = selectPTULocalizations([
        entry('5.0(PU)_CNE_V2', 'PU', '2026-11-01 10:00'),
        entry('5.0(PTU)_CNE_V1', 'PTU', '2026-11-13 11:23'),
      ]);
      expect(newerPTU.keys, ['5.0(PTU)_CNE_V1']);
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
      expect(r.keys, ['5.1(PU)_CN_V1']);
    });

    test('explicit type_id overrides the parsed type', () {
      final r = selectPTULocalizations([
        entry('5.1(PU)_CN_FULL_V1', 'PU', '2026-12-01 10:00', typeId: 'CN'),
        entry('5.0(PTU)_CN_V1', 'PTU', '2026-11-13 11:23'),
      ]);
      expect(r.keys, ['5.1(PU)_CN_FULL_V1']);
    });

    test('LIVE shows PU entries only', () {
      final r = selectPULocalizations([
        entry('4.10.3(PU)_CN_V0.2', 'PU', '2026-11-23 21:55'),
        entry('5.0(PTU)_CN_V1', 'PTU', '2026-11-13 11:23'),
      ]);
      expect(r.keys, ['4.10.3(PU)_CN_V0.2']);
    });
  });
}
