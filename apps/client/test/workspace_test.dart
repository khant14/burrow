// Tabs, panes and the checks a session makes before it dials. The Rust
// library isn't loaded here, so a session that gets as far as dialing fails.
import 'dart:async';

import 'package:burrow/models/host.dart';
import 'package:burrow/state/workspace.dart';
import 'package:flutter_secure_storage/flutter_secure_storage.dart';
import 'package:flutter_test/flutter_test.dart';

Host host(String label, {AuthMethod auth = AuthMethod.password}) =>
    Host(id: label, label: label, hostname: '$label.lan', auth: auth);

Future<void> settle(TerminalSession s) async {
  for (var i = 0; i < 200 && s.status == SessionStatus.connecting; i++) {
    await Future<void>.delayed(const Duration(milliseconds: 1));
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  setUp(() => FlutterSecureStorage.setMockInitialValues({}));

  Workspace workspace() => Workspace()..askPassword = (_) async => 'pw';

  test('closing a tab to the left keeps the same tab in front', () async {
    final ws = workspace();
    for (final l in ['a', 'b', 'c', 'd']) {
      await ws.open(host(l));
    }
    ws.focus(2);
    ws.closeTab(0);
    expect(ws.active!.active.host.label, 'c');
    ws.closeTab(ws.activeIndex);
    expect(ws.active!.active.host.label, 'd');
    ws.closeTab(1);
    expect(ws.active!.active.host.label, 'b');
    ws.closeTab(5); // a stale index is ignored
    expect(ws.tabs, hasLength(1));
  });

  test('a split whose tab closed meanwhile opens in a new tab', () async {
    final ws = workspace();
    await ws.open(host('a'));
    final password = Completer<String?>();
    ws.askPassword = (_) => password.future;
    final split = ws.split(host('b'));
    ws.closeTab(0);
    password.complete('pw');
    await split;
    expect(ws.tabs.single.panes.single.host.label, 'b');
  });

  test('a host set to use a jump host is not dialed directly', () async {
    final ws = workspace();
    final s = await ws.open(host('a')..jumpHost = 'me@bastion');
    await settle(s!);
    expect(s.status, SessionStatus.failed);
    expect(s.error, contains('jump host'));
  });

  test('a key host without a key here says so', () async {
    final ws = workspace();
    final s = await ws.open(
      host('a', auth: AuthMethod.key)..keyPath = '/nowhere/id_ed25519',
    );
    await settle(s!);
    expect(s.status, SessionStatus.failed);
    expect(s.error, contains('no private key'));
  });
}
