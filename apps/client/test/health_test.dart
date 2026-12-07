// Host health checks stay rare: every couple of minutes, less often for a
// host that doesn't answer, none while Burrow is out of sight, none when off.
import 'dart:io';
import 'dart:ui' show AppLifecycleState;

import 'package:burrow/models/host.dart';
import 'package:burrow/state/app_state.dart';
import 'package:burrow/state/health.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';

Host host(String id) => Host(id: id, label: id, hostname: '$id.lan');

/// What the platform sends when the app goes out of sight or comes back.
Future<void> lifecycle(AppLifecycleState s) => TestDefaultBinaryMessengerBinding
    .instance
    .defaultBinaryMessenger
    .handlePlatformMessage(
      'flutter/lifecycle',
      const StringCodec().encodeMessage(s.toString()),
      (_) {},
    );

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  late Directory dir;
  late AppState app;
  final t0 = DateTime(2026);
  var now = t0;
  // The minutes at which each host was checked.
  late Map<String, List<int>> checks;
  late Set<String> down;

  setUp(() async {
    dir = Directory.systemTemp.createTempSync('burrow-health');
    app = await AppState.load(path: '${dir.path}/burrow.json');
    now = t0;
    checks = {};
    down = {};
  });
  tearDown(() async {
    await lifecycle(AppLifecycleState.resumed);
    dir.deleteSync(recursive: true);
  });

  Future<void> settle() => Future<void>.delayed(Duration.zero);

  Future<HealthMonitor> start(List<Host> hosts) async {
    hosts.forEach(app.upsertHost);
    final health = HealthMonitor(
      app,
      probe: (h, _) async {
        (checks[h] ??= []).add(now.difference(t0).inMinutes);
        return down.contains(h) ? null : 20;
      },
      now: () => now,
    );
    addTearDown(health.dispose);
    await settle();
    return health;
  }

  Future<void> at(int minute, HealthMonitor health) async {
    now = t0.add(Duration(minutes: minute));
    health.tick();
    await settle();
  }

  test('a host that does not answer is checked less and less often', () async {
    down.add('gone.lan');
    final health = await start([host('web'), host('gone')]);
    for (var m = 1; m <= 60; m++) {
      await at(m, health);
    }
    expect(checks['web.lan'], [for (var m = 0; m <= 60; m += 2) m]);
    expect(checks['gone.lan'], [0, 2, 6, 14, 30, 60]);
    expect(health.latest('web'), 20);
    expect(health.checked('gone'), isTrue);
    expect(health.latest('gone'), isNull);

    // Once it answers again, it's back to every couple of minutes.
    down.clear();
    for (var m = 61; m <= 94; m++) {
      await at(m, health);
    }
    expect(checks['gone.lan']!.skip(6), [90, 92, 94]);
    expect(health.latest('gone'), 20);
  });

  test('nothing is checked while Burrow is out of sight', () async {
    final health = await start([host('web')]);
    await lifecycle(AppLifecycleState.paused);
    for (var m = 1; m <= 10; m++) {
      await at(m, health);
    }
    expect(checks['web.lan'], [0]);
    await lifecycle(AppLifecycleState.resumed);
    await settle();
    expect(checks['web.lan'], [0, 10]);
  });

  test('turning checks off forgets what was measured', () async {
    final health = await start([host('web')]);
    expect(health.checked('web'), isTrue);
    app.setHealthChecks(false);
    expect(health.checked('web'), isFalse);
    expect(
      (await AppState.load(path: '${dir.path}/burrow.json')).healthChecks,
      isFalse,
    );
    await at(10, health);
    expect(checks['web.lan'], [0]);

    app.setHealthChecks(true);
    await settle();
    expect(checks['web.lan'], [0, 10]);
    expect(health.latest('web'), 20);
  });

  test('a host moved to a new address is checked there right away', () async {
    final health = await start([host('web')]);
    app.upsertHost(host('web')..hostname = 'new.lan');
    await settle();
    expect(checks['new.lan'], [0]);
    expect(health.samples('web'), [20]);
  });
}
