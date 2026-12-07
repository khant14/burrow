// The sync sign-in dialog: layout at default and large text sizes, the
// plain-http warning and the invite code.
import 'package:burrow/main.dart';
import 'package:burrow/state/app_state.dart';
import 'package:burrow/state/health.dart';
import 'package:burrow/state/sync.dart';
import 'package:burrow/state/workspace.dart';
import 'package:burrow/ui/widgets/sync_panel.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';

const _warning = "This server isn't using https";

Future<void> _open(WidgetTester tester) async {
  tester.view.physicalSize = const Size(1280, 800);
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.reset);
  final app = await AppState.load(path: '/nonexistent/burrow.json');
  final health = HealthMonitor(app);
  addTearDown(health.dispose);
  await tester.pumpWidget(
    BurrowApp(
      app: app,
      workspace: Workspace(),
      health: health,
      sync: SyncService(app, secrets: MemorySecrets(), auto: false),
    ),
  );
  showSyncSignIn(tester.element(find.byType(Scaffold).first));
  await tester.pumpAndSettle();
}

void main() {
  test('plain http to another machine is flagged', () {
    for (final s in [
      'nas:8080',
      'mac-mini.local:8080',
      '192.168.1.5:8080',
      '10.0.0.2',
      'http://sync.example.com',
      'HTTP://203.0.113.7:8080/',
      'http://[fd00::1]:8080',
    ]) {
      expect(sendsInTheClear(s), isTrue, reason: s);
    }
    for (final s in [
      '',
      'localhost:8080',
      '127.0.0.1:8080',
      'http://localhost',
      'http://[::1]:8080',
      'sync.example.com', // gets https
      'https://192.168.1.5',
      ' https://nas:8443 ',
      '100.116.132.100:8080', // Tailscale
      'http://nas.tail1234.ts.net:8080',
    ]) {
      expect(sendsInTheClear(s), isFalse, reason: s);
    }
  });

  testWidgets('the dialog warns about plain http as the address is typed', (
    tester,
  ) async {
    await _open(tester);
    final server = find.byType(TextField).first;
    expect(find.textContaining(_warning), findsNothing);
    await tester.enterText(server, '192.168.1.5:8080');
    await tester.pump();
    expect(find.textContaining(_warning), findsOneWidget);
    await tester.enterText(server, 'https://192.168.1.5');
    await tester.pump();
    expect(find.textContaining(_warning), findsNothing);
  });

  testWidgets('an invite code can be given when creating an account', (
    tester,
  ) async {
    await _open(tester);
    expect(find.widgetWithText(TextField, 'Invite code'), findsNothing);
    await tester.tap(find.text('New here? Create an account'));
    await tester.pumpAndSettle();
    expect(find.widgetWithText(TextField, 'Invite code'), findsOneWidget);
    // Enter in the password moves on to it instead of submitting.
    await tester.enterText(find.widgetWithText(TextField, 'Password'), 'pw');
    await tester.testTextInput.receiveAction(TextInputAction.next);
    await tester.pump();
    final invite = tester.widget<TextField>(
      find.widgetWithText(TextField, 'Invite code'),
    );
    expect(invite.focusNode!.hasFocus, isTrue);
  });

  for (final scale in [1.0, 1.3, 2.0]) {
    for (final create in [false, true]) {
      testWidgets('sign-in dialog fits (create: $create, text x$scale)', (
        tester,
      ) async {
        tester.platformDispatcher.textScaleFactorTestValue = scale;
        addTearDown(tester.platformDispatcher.clearAllTestValues);
        await _open(tester);
        // With the plain-http warning showing, for the tallest state.
        await tester.enterText(find.byType(TextField).first, 'nas:8080');
        await tester.pump();
        if (create) {
          final link = find.text('New here? Create an account');
          await tester.ensureVisible(link);
          await tester.pumpAndSettle();
          await tester.tap(link);
          await tester.pumpAndSettle();
          expect(find.text('Create a sync account'), findsOneWidget);
        }
        // Show an error line too, the tallest state.
        await tester.ensureVisible(find.byType(FilledButton).last);
        await tester.pumpAndSettle();
        await tester.tap(find.byType(FilledButton).last);
        await tester.pumpAndSettle();
        expect(tester.takeException(), isNull);
        await tester.pumpWidget(const SizedBox());
      });
    }
  }
}
