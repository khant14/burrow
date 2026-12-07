// The desktop layout: host editor, command palette and app shortcuts.
import 'dart:io';

import 'package:burrow/main.dart';
import 'package:burrow/models/host.dart';
import 'package:burrow/src/rust/api/ssh.dart';
import 'package:burrow/state/app_state.dart';
import 'package:burrow/state/health.dart';
import 'package:burrow/state/sync.dart';
import 'package:burrow/state/workspace.dart';
import 'package:burrow/ui/desktop/command_palette.dart';
import 'package:burrow/ui/widgets/common.dart';
import 'package:burrow/ui/widgets/host_editor.dart';
import 'package:flutter/services.dart';
import 'package:flutter_secure_storage/flutter_secure_storage.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';

void main() {
  late Directory dir;
  setUp(() {
    dir = Directory.systemTemp.createTempSync('burrow-editor');
    FlutterSecureStorage.setMockInitialValues({});
  });
  tearDown(() => dir.deleteSync(recursive: true));

  Future<AppState> pumpApp(WidgetTester tester, List<Host> hosts) async {
    tester.view.physicalSize = const Size(1280, 800);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    final app = await AppState.load(path: '${dir.path}/burrow.json');
    hosts.forEach(app.upsertHost);
    // Health checks open sockets; give them an empty store.
    final health = HealthMonitor(
      await AppState.load(path: '${dir.path}/none.json'),
    );
    addTearDown(health.dispose);
    await tester.pumpWidget(
      BurrowApp(
        app: app,
        workspace: Workspace(),
        health: health,
        sync: SyncService(app, secrets: MemorySecrets(), auto: false),
      ),
    );
    await tester.pump();
    return app;
  }

  Future<void> edit(WidgetTester tester, Host h) async {
    editHost(
      tester.element(find.byType(Scaffold).first),
      host: h,
      compact: false,
    );
    await tester.pumpAndSettle();
  }

  testWidgets('the welcome screen fits the narrowest wide window', (
    tester,
  ) async {
    await pumpApp(tester, []);
    // Just above where the phone layout takes over, with the sidebar open.
    tester.view.physicalSize = const Size(700, 600);
    await tester.pumpAndSettle();
    expect(find.text('Make yourself at home'), findsOneWidget);
    expect(tester.takeException(), isNull);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('removing a host asks first', (tester) async {
    final app = await pumpApp(tester, [
      Host(id: 'web', label: 'web', hostname: 'web.lan'),
    ]);
    await edit(tester, app.hosts.single);
    await tester.tap(find.text('Delete'));
    await tester.pumpAndSettle();
    expect(find.text('Remove web?'), findsOneWidget);
    await tester.tap(find.text('Cancel').last);
    await tester.pumpAndSettle();
    expect(app.hosts, hasLength(1));

    await tester.tap(find.text('Delete'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Remove'));
    await tester.pumpAndSettle();
    expect(app.hosts, isEmpty);
    expect(find.text('Edit web'), findsNothing);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('a port out of range is not saved', (tester) async {
    final app = await pumpApp(tester, [
      Host(id: 'web', label: 'web', hostname: 'web.lan'),
    ]);
    await edit(tester, app.hosts.single);
    await tester.enterText(find.widgetWithText(TextField, 'Port'), '70000');
    await tester.tap(find.text('Save'));
    await tester.pumpAndSettle();
    expect(find.text('1 to 65535'), findsOneWidget);
    expect(app.hosts.single.port, 22);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('editing keeps a key path that only another device uses', (
    tester,
  ) async {
    // The test platform (Android) keeps keys in the keychain.
    final app = await pumpApp(tester, [
      Host(
        id: 'web',
        label: 'web',
        hostname: 'web.lan',
        auth: AuthMethod.key,
        keyPath: '~/.ssh/id_work',
      ),
    ]);
    await edit(tester, app.hosts.single);
    await tester.enterText(find.widgetWithText(TextField, 'Label'), 'web-1');
    await tester.tap(find.text('Save'));
    await tester.pumpAndSettle();
    expect(app.hosts.single.label, 'web-1');
    expect(app.hosts.single.keyPath, '~/.ssh/id_work');
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('the palette keeps the selection in view', (tester) async {
    await pumpApp(tester, []);
    showCommandPalette(tester.element(find.byType(Scaffold).first), [
      for (var i = 0; i < 40; i++)
        PaletteAction(title: 'Action $i', icon: Icons.circle, run: () {}),
    ]);
    await tester.pumpAndSettle();
    for (var i = 0; i < 30; i++) {
      await tester.sendKeyEvent(LogicalKeyboardKey.arrowDown);
      await tester.pumpAndSettle();
    }
    final list = tester.getRect(find.byType(ListView).last);
    final row = tester.getRect(find.text('Action 30'));
    expect(row.top, greaterThanOrEqualTo(list.top));
    expect(row.bottom, lessThanOrEqualTo(list.bottom));
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('app shortcuts wait while a dialog is open', (tester) async {
    await pumpApp(tester, []);
    // Ctrl+Shift+B toggles the sidebar off Apple platforms.
    Future<void> toggleSidebar() async {
      await tester.sendKeyDownEvent(LogicalKeyboardKey.controlLeft);
      await tester.sendKeyDownEvent(LogicalKeyboardKey.shiftLeft);
      await tester.sendKeyEvent(LogicalKeyboardKey.keyB);
      await tester.sendKeyUpEvent(LogicalKeyboardKey.shiftLeft);
      await tester.sendKeyUpEvent(LogicalKeyboardKey.controlLeft);
      await tester.pumpAndSettle();
    }

    final hide = find.byTooltip('Hide the sidebar  Ctrl+Shift+B');
    final show = find.byTooltip('Show the sidebar  Ctrl+Shift+B');
    expect(hide, findsOneWidget);
    await toggleSidebar();
    expect(show, findsOneWidget);

    final answer = confirm(
      tester.element(find.byType(Scaffold).first),
      title: 'Sure?',
      body: 'A dialog over the shell.',
      action: 'Yes',
    );
    await tester.pumpAndSettle();
    await toggleSidebar();
    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    expect(await answer, isFalse);
    expect(show, findsOneWidget);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('touching where a hidden close button sits switches tabs', (
    tester,
  ) async {
    await pumpApp(tester, []);
    final ws = Scope.of(tester.element(find.byType(Scaffold).first)).workspace;
    // Key hosts with no key here fail at once, without asking for anything.
    for (final l in ['alpha', 'beta']) {
      await ws.open(
        Host(id: l, label: l, hostname: '$l.lan', auth: AuthMethod.key),
      );
    }
    await tester.pumpAndSettle();
    final closes = find.byIcon(Icons.close);
    expect(closes, findsNWidgets(2));
    // A touch, so no hover: alpha's close button stays hidden.
    await tester.tapAt(tester.getCenter(closes.first));
    await tester.pumpAndSettle();
    expect(ws.tabs, hasLength(2));
    expect(ws.activeIndex, 0);
    // Now that alpha is in front, its close button works.
    await tester.tapAt(tester.getCenter(closes.first));
    await tester.pumpAndSettle();
    expect(ws.tabs.single.active.host.label, 'beta');
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('a server key is shown before it is trusted', (tester) async {
    await pumpApp(tester, []);
    final ctx = tester.element(find.byType(Scaffold).first);
    HostKey key({required bool changed}) => HostKey(
      key: 'ssh-ed25519 AAAA',
      fingerprint: 'SHA256:abc',
      kind: 'ED25519',
      changed: changed,
    );

    final first = askTrustHostKey(ctx, 'web', key(changed: false));
    await tester.pumpAndSettle();
    expect(find.text('ED25519  SHA256:abc'), findsOneWidget);
    expect(
      find.text('ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub'),
      findsOneWidget,
    );
    await tester.tap(find.text('Trust and connect'));
    await tester.pumpAndSettle();
    expect(await first, isTrue);

    final changed = askTrustHostKey(ctx, 'web', key(changed: true));
    await tester.pumpAndSettle();
    expect(find.text("web's key has changed"), findsOneWidget);
    expect(find.text('Trust the new key'), findsOneWidget);
    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    expect(await changed, isFalse);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('long-pressing a host opens its menu', (tester) async {
    await pumpApp(tester, [Host(id: 'web', label: 'web', hostname: 'web.lan')]);
    await tester.longPress(find.text('web'));
    await tester.pumpAndSettle();
    expect(find.text('Edit…'), findsOneWidget);
    await tester.pumpWidget(const SizedBox());
  });
}
