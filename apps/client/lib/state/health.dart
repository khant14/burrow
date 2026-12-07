import 'dart:async';
import 'dart:io';

import 'package:material_ui/material_ui.dart';

import 'app_state.dart';

/// Times a TCP connect to a host's SSH port, in ms; null when nothing answers.
typedef Probe = Future<int?> Function(String host, int port);

/// Lightweight reachability: times a TCP connect to each host's SSH port.
/// No login, no credentials; it only tells you whether the door is open and
/// how far away it is.
///
/// sshd logs each check as a dropped connection, and strict intrusion
/// blockers can count those against you. So checks stay rare: every
/// [interval] while Burrow is on screen, less and less often for a host that
/// doesn't answer, none while Burrow is out of sight, and none at all when
/// turned off in Settings.
class HealthMonitor extends ChangeNotifier with WidgetsBindingObserver {
  HealthMonitor(this.app, {Probe? probe, DateTime Function()? now})
    : _probe = probe ?? _connect,
      _now = now ?? DateTime.now {
    app.addListener(_kick);
    WidgetsBinding.instance.addObserver(this);
    _timer = Timer.periodic(const Duration(seconds: 15), (_) => tick());
    _kick();
  }

  static const interval = Duration(minutes: 2);
  static const longest = Duration(minutes: 30);
  static const keep = 16;

  final AppState app;
  final Probe _probe;
  final DateTime Function() _now;
  late final Timer _timer;
  final Map<String, List<int?>> _samples = {};

  /// The address each host's samples were taken at.
  final Map<String, String> _targets = {};

  /// When each host is next due a check, and how many in a row went unanswered.
  final Map<String, DateTime> _due = {};
  final Map<String, int> _misses = {};
  final Set<String> _inFlight = {};
  bool _onScreen = _visible(WidgetsBinding.instance.lifecycleState);
  bool _disposed = false;

  List<int?> samples(String hostId) => _samples[hostId] ?? const [];

  /// Latest round trip in ms, null when unreachable, or no entry when not checked yet.
  int? latest(String hostId) => samples(hostId).lastOrNull;
  bool checked(String hostId) => samples(hostId).isNotEmpty;

  /// Inactive is a desktop window without focus: still in sight. Before the
  /// first report the state is unknown, and the app is starting in front.
  static bool _visible(AppLifecycleState? s) => switch (s) {
    null || AppLifecycleState.resumed || AppLifecycleState.inactive => true,
    _ => false,
  };

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    _onScreen = _visible(state);
    tick();
  }

  void _kick() {
    if (!app.healthChecks) {
      // Turned off: forget what was measured, so no stale badges linger.
      if (_targets.isEmpty && _samples.isEmpty) return;
      for (final m in [_targets, _samples, _due, _misses]) {
        m.clear();
      }
      notifyListeners();
      return;
    }
    final ids = <String>{};
    for (final h in app.hosts) {
      ids.add(h.id);
      final target = '${h.hostname}:${h.port}';
      // New host, or a new address: check it now, and drop what was measured
      // at the old address.
      if (_targets[h.id] != target) {
        _targets[h.id] = target;
        _samples.remove(h.id);
        _due.remove(h.id);
        _misses.remove(h.id);
      }
    }
    for (final m in [_targets, _samples, _due, _misses]) {
      m.removeWhere((id, _) => !ids.contains(id));
    }
    tick();
  }

  /// Checks the hosts that are due. Runs on a timer; tests call it directly.
  @visibleForTesting
  void tick() {
    if (_disposed || !_onScreen || !app.healthChecks) return;
    final now = _now();
    for (final h in app.hosts) {
      final due = _due[h.id];
      if (due == null || !now.isBefore(due)) _check(h.id, h.hostname, h.port);
    }
  }

  Future<void> _check(String id, String host, int port) async {
    final target = '$host:$port';
    final key = '$id@$target';
    if (!_inFlight.add(key)) return;
    final ms = await _probe(host, port);
    _inFlight.remove(key);
    // The host may have been removed or moved, or checks turned off, meanwhile.
    if (_disposed || _targets[id] != target) return;
    final misses = ms == null ? (_misses[id] ?? 0) + 1 : 0;
    _misses[id] = misses;
    // A host that doesn't answer is tried less and less often: after 2, 4, 8
    // and 16 minutes, then every half hour until it answers again.
    final wait = interval * (1 << (misses - 1).clamp(0, 4));
    _due[id] = _now().add(wait < longest ? wait : longest);
    final list = _samples.putIfAbsent(id, () => []);
    list.add(ms);
    if (list.length > keep) list.removeAt(0);
    notifyListeners();
  }

  static Future<int?> _connect(String host, int port) async {
    final sw = Stopwatch()..start();
    try {
      final sock = await Socket.connect(
        host,
        port,
        timeout: const Duration(seconds: 3),
      );
      final ms = sw.elapsedMilliseconds;
      sock.destroy();
      return ms;
    } catch (_) {
      return null;
    }
  }

  @override
  void dispose() {
    _disposed = true;
    _timer.cancel();
    app.removeListener(_kick);
    WidgetsBinding.instance.removeObserver(this);
    super.dispose();
  }
}
