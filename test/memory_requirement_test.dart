import 'package:flutter_test/flutter_test.dart';
import 'package:starcitizen_doctor/common/helper/memory_requirement.dart';

void main() {
  group('MemoryRequirement.check', () {
    test('16GB reported as 15.87 (hardware reserved) is not below minimum', () {
      expect(MemoryRequirement.check(15.87), MemoryCheckLevel.belowRecommended);
    });

    test('below 16GB is below minimum', () {
      expect(MemoryRequirement.check(8), MemoryCheckLevel.belowMinimum);
      expect(MemoryRequirement.check(15.4), MemoryCheckLevel.belowMinimum);
    });

    test('16GB to under 32GB is below recommended', () {
      expect(MemoryRequirement.check(16), MemoryCheckLevel.belowRecommended);
      expect(MemoryRequirement.check(24), MemoryCheckLevel.belowRecommended);
      expect(MemoryRequirement.check(31.4), MemoryCheckLevel.belowRecommended);
    });

    test('32GB, including 31.8 reported, is ok', () {
      expect(MemoryRequirement.check(31.8), MemoryCheckLevel.ok);
      expect(MemoryRequirement.check(32), MemoryCheckLevel.ok);
      expect(MemoryRequirement.check(64), MemoryCheckLevel.ok);
    });

    test('unknown size (0) is never reported', () {
      expect(MemoryRequirement.check(0), MemoryCheckLevel.ok);
      expect(MemoryRequirement.check(-1), MemoryCheckLevel.ok);
    });
  });

  test('displayGB rounds instead of truncating', () {
    expect(MemoryRequirement.displayGB(15.87), 16);
    expect(MemoryRequirement.displayGB(31.8), 32);
    expect(MemoryRequirement.displayGB(7.4), 7);
  });
}
