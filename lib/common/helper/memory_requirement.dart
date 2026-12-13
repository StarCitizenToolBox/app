/// Physical memory thresholds used by the game doctor.
class MemoryRequirement {
  /// Below this the game is unlikely to run at all.
  static const int minimumGB = 16;

  /// Below this the game runs but crashes from memory pressure are common.
  static const int recommendedGB = 32;

  /// Firmware and hardware reservations can make an N GB machine report a
  /// little under N; this keeps it from being flagged against threshold N.
  static const double toleranceGB = 0.5;

  /// [memoryGB] is the fractional size the system reports. 0 or less means
  /// the size could not be read, which is never reported as a problem.
  static MemoryCheckLevel check(double memoryGB) {
    if (memoryGB <= 0) return MemoryCheckLevel.ok;
    final adjusted = memoryGB + toleranceGB;
    if (adjusted < minimumGB) return MemoryCheckLevel.belowMinimum;
    if (adjusted < recommendedGB) return MemoryCheckLevel.belowRecommended;
    return MemoryCheckLevel.ok;
  }

  /// Whole GB for display: 15.87 shows as 16, not 15.
  static int displayGB(double memoryGB) => memoryGB.round();
}

enum MemoryCheckLevel { ok, belowRecommended, belowMinimum }
