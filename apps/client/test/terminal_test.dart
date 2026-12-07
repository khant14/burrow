// Keys in the terminal: copy and paste must not take keys the shell needs.
// The Rust library isn't loaded here, so the session never connects; what
// typing would send to the shell is caught instead.
import 'dart:io';

import 'package:burrow/models/host.dart';
import 'package:burrow/state/app_state.dart';
import 'package:burrow/state/health.dart';
import 'package:burrow/state/sync.dart';
import 'package:burrow/state/workspace.dart';
import 'package:burrow/ui/theme.dart';
import 'package:burrow/ui/widgets/common.dart';
import 'package:burrow/ui/widgets/terminal_pane.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';

void main() {
  late Directory dir;
  setUp(() => dir = Directory.systemTemp.createTempSync('burrow-terminal'));
  tearDown(() => dir.deleteSync(recursive: true));

  /// Shows a terminal with "ls" on the clipboard. Returns what it sends.
  Future<List<String>> pumpTerminal(WidgetTester tester) async {
    final app = await AppState.load(path: '${dir.path}/burrow.json');
    final health = HealthMonitor(app);
    addTearDown(health.dispose);
    final s = TerminalSession(
      Host(id: 'web', label: 'web', hostname: 'web.lan'),
      'pw',
    );
    addTearDown(s.dispose);
    final sent = <String>[];
    s.terminal.onOutput = sent.add;
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(
      SystemChannels.platform,
      (call) async =>
          call.method == 'Clipboard.getData' ? {'text': 'ls'} : null,
    );
    addTearDown(
      () => messenger.setMockMethodCallHandler(SystemChannels.platform, null),
    );
    await tester.pumpWidget(
      Scope(
        app: app,
        workspace: Workspace(),
        health: health,
        sync: SyncService(app, secrets: MemorySecrets(), auto: false),
        child: MaterialApp(
          theme: buildTheme(Brightness.dark),
          home: Scaffold(body: TerminalPane(session: s)),
        ),
      ),
    );
    await tester.pump();
    return sent;
  }

  Future<void> press(
    WidgetTester tester,
    LogicalKeyboardKey key, {
    bool ctrl = false,
    bool shift = false,
    bool meta = false,
  }) async {
    final held = [
      if (ctrl) LogicalKeyboardKey.controlLeft,
      if (shift) LogicalKeyboardKey.shiftLeft,
      if (meta) LogicalKeyboardKey.metaLeft,
    ];
    for (final k in held) {
      await tester.sendKeyDownEvent(k);
    }
    await tester.sendKeyEvent(key);
    for (final k in held.reversed) {
      await tester.sendKeyUpEvent(k);
    }
    await tester.pump();
  }

  testWidgets('Ctrl keys reach the shell, and copy and paste take Shift', (
    tester,
  ) async {
    final sent = await pumpTerminal(tester);
    await press(tester, LogicalKeyboardKey.keyA, ctrl: true);
    await press(tester, LogicalKeyboardKey.keyV, ctrl: true);
    expect(sent.join(), '\x01\x16');
    sent.clear();
    await press(tester, LogicalKeyboardKey.keyV, ctrl: true, shift: true);
    await press(tester, LogicalKeyboardKey.insert, shift: true);
    expect(sent.join(), 'lsls');
  }, variant: TargetPlatformVariant.only(TargetPlatform.linux));

  testWidgets('on a Mac, ⌘V pastes and Ctrl+V reaches the shell', (
    tester,
  ) async {
    final sent = await pumpTerminal(tester);
    await press(tester, LogicalKeyboardKey.keyV, meta: true);
    await press(tester, LogicalKeyboardKey.keyV, ctrl: true);
    expect(sent.join(), 'ls\x16');
  }, variant: TargetPlatformVariant.only(TargetPlatform.macOS));
}
