// Checking a server's key before signing in, with the Rust side faked: a
// server that always presents [FakeApi.serverKey].
import 'dart:async';
import 'dart:convert';
import 'dart:typed_data';

import 'package:burrow/models/host.dart';
import 'package:burrow/src/rust/api/ssh.dart';
import 'package:burrow/src/rust/frb_generated.dart';
import 'package:burrow/state/host_keys.dart';
import 'package:burrow/state/workspace.dart';
import 'package:flutter_test/flutter_test.dart';

/// A shell that prints "hi" and stays open.
class FakeSsh implements SshSession {
  final acks = <int>[];

  @override
  Stream<Uint8List> output() =>
      (StreamController<Uint8List>()..add(utf8.encode('hi'))).stream;

  @override
  void ack({required int bytes}) => acks.add(bytes);

  @override
  void resize({required int cols, required int rows}) {}

  @override
  void close() {}

  @override
  dynamic noSuchMethod(Invocation i) => super.noSuchMethod(i);
}

class FakeApi implements RustLibApi {
  static const serverKey = 'ssh-ed25519 AAAAserver';

  /// The saved key each dial came with.
  final dials = <String?>[];
  FakeSsh? shell;

  @override
  Future<SshSession> crateApiSshSshSessionConnect({
    required SshTarget target,
    required int cols,
    required int rows,
  }) async {
    dials.add(target.hostKey);
    if (target.hostKey != serverKey) {
      throw ConnectError(
        message: 'host key not trusted',
        hostKey: HostKey(
          key: serverKey,
          fingerprint: 'SHA256:server',
          kind: 'ED25519',
          changed: target.hostKey != null,
        ),
      );
    }
    return shell = FakeSsh();
  }

  @override
  dynamic noSuchMethod(Invocation i) => super.noSuchMethod(i);
}

Future<void> settle(TerminalSession s) async {
  for (var i = 0; i < 200 && s.status == SessionStatus.connecting; i++) {
    await Future<void>.delayed(const Duration(milliseconds: 1));
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  final api = FakeApi();
  setUpAll(() => RustLib.initMock(api: api));
  setUp(api.dials.clear);

  final host = Host(id: 'web', label: 'web', hostname: 'web.lan');

  /// Connects, answering each "trust this key?" with the next of [answers].
  Future<(TerminalSession, List<HostKey>)> open(
    HostKeyStore keys,
    List<bool> answers,
  ) async {
    final asked = <HostKey>[];
    final s = TerminalSession(
      host,
      'pw',
      hostKeys: keys,
      askHostKey: (key) async {
        asked.add(key);
        return answers.removeAt(0);
      },
    );
    await settle(s);
    return (s, asked);
  }

  test('a first visit shows the key, then saves it and connects', () async {
    final keys = MemoryHostKeys();
    final (s, asked) = await open(keys, [true]);
    expect(asked.single.changed, isFalse);
    expect(asked.single.fingerprint, 'SHA256:server');
    expect(keys.hostKey('web.lan', 22), FakeApi.serverKey);
    expect(api.dials, [null, FakeApi.serverKey]);
    expect(s.status, SessionStatus.connected);

    // Output reaches the terminal, then is acknowledged so more can come.
    await Future<void>.delayed(Duration.zero);
    expect(s.terminal.buffer.getText(), contains('hi'));
    expect(api.shell!.acks, [2]);

    // The next visit goes straight in.
    final (_, again) = await open(keys, []);
    expect(again, isEmpty);
  });

  test('a key that is not trusted is not saved', () async {
    final keys = MemoryHostKeys();
    final (s, _) = await open(keys, [false]);
    expect(s.status, SessionStatus.failed);
    expect(s.error, contains("wasn't trusted"));
    expect(keys.keys, isEmpty);
    expect(api.dials, [null]);
  });

  test('a changed key stops the connection unless trusted again', () async {
    final keys = MemoryHostKeys()
      ..trustHostKey('web.lan', 22, 'ssh-ed25519 AAAAold');
    final (s, asked) = await open(keys, [false]);
    expect(asked.single.changed, isTrue);
    expect(s.status, SessionStatus.failed);
    expect(s.error, contains('has changed'));
    expect(keys.hostKey('web.lan', 22), 'ssh-ed25519 AAAAold');

    final (again, _) = await open(keys, [true]);
    expect(again.status, SessionStatus.connected);
    expect(keys.hostKey('web.lan', 22), FakeApi.serverKey);
  });
}
