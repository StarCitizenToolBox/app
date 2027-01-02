// Writes the box that crates/core/src/hive.rs is tested against:
//   dart run test/baseline/make_hive_fixture.dart crates/core/tests/fixtures
import 'dart:io';

import 'package:hive_ce/hive.dart';

Future<void> main(List<String> args) async {
  final temp = await Directory.systemTemp.createTemp('hive_fixture');
  Hive.init(temp.path);
  final box = await Hive.openBox('app_conf', compactionStrategy: (_, _) => false);
  await box.put('app_locale', 'en');
  await box.put('removed', 'gone');
  await box.putAll({
    'app_locale': 'zh_CN',
    'custom_game_path': r'D:\Games\StarCitizen\LIVE',
    'isUseInternalDNS': true,
    'guide_version': 3,
    'ratio': 0.5,
    'nothing': null,
    'localization_extensions': <String>['mission_hint.ini', 'ore_info.ini'],
    'mixed': <dynamic>[
      1,
      '二',
      false,
      <double>[2.5],
    ],
    'map': {
      'k': 'v',
      7: <int>[1, 2],
    },
  });
  await box.put(42, 'integer key');
  await box.delete('removed');
  await Hive.close();
  await Directory(args.single).create(recursive: true);
  await File('${temp.path}/app_conf.hive').copy('${args.single}/app_conf.hive');
  await temp.delete(recursive: true);
}
