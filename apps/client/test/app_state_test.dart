// The local store: surviving damaged files, and the sync bookkeeping.
import 'dart:convert';
import 'dart:io';

import 'package:burrow/models/host.dart';
import 'package:burrow/models/ssh_config.dart';
import 'package:burrow/src/rust/api/sync.dart';
import 'package:burrow/state/app_state.dart';
import 'package:burrow/state/sync.dart';
import 'package:flutter_test/flutter_test.dart';

/// A keychain that can't be opened right now.
class LockedSecrets implements SecretStore {
  @override
  Future<String?> read(String key) async => throw StateError('locked');
  @override
  Future<void> write(String key, String value) async {}
  @override
  Future<void> delete(String key) async {}
}

void main() {
  late Directory dir;
  late String path;
  setUp(() {
    dir = Directory.systemTemp.createTempSync('burrow-state');
    path = '${dir.path}/burrow.json';
  });
  tearDown(() => dir.deleteSync(recursive: true));

  List<String> leftovers() => dir
      .listSync()
      .map((f) => f.uri.pathSegments.last)
      .where((n) => n != 'burrow.json')
      .toList();

  Map<String, dynamic> host(String id, {String auth = 'password'}) => {
    'id': id,
    'label': id,
    'hostname': '$id.lan',
    'auth': auth,
  };

  test('a damaged store is set aside before anything overwrites it', () async {
    File(path).writeAsStringSync('{"hosts": [');
    final s = await AppState.load(path: path);
    expect(s.hosts, isEmpty);
    expect(leftovers().single, startsWith('burrow.json.unreadable-'));
  });

  test('a host this version cannot read leaves the others', () async {
    File(path).writeAsStringSync(
      jsonEncode({
        'hosts': [host('web'), host('new', auth: 'from-the-future')],
        'snippets': [],
      }),
    );
    final s = await AppState.load(path: path);
    expect(s.hosts.map((h) => h.id), ['web']);
    expect(leftovers().single, startsWith('burrow.json.unreadable-'));
  });

  test('saving replaces the file whole', () async {
    final s = await AppState.load(path: path);
    s.upsertHost(Host(id: 'web', label: 'web', hostname: 'web.lan'));
    expect(leftovers(), isEmpty);
    final again = await AppState.load(path: path);
    expect(again.hosts.single.hostname, 'web.lan');
  });

  test('a host without sync bookkeeping is pushed and settles', () async {
    File(path).writeAsStringSync(
      jsonEncode({
        'hosts': [host('old')],
        'snippets': [],
        'sync': {'server': 'http://s', 'email': 'e', 'cursor': 3},
      }),
    );
    final s = await AppState.load(path: path);
    final snapshot = s.syncSnapshot();
    expect(snapshot.single.dirty, isTrue);
    expect(snapshot.single.updatedAt, greaterThan(0));
    s.applySyncRound(
      const SyncRound(apply: [], pushed: ['old'], cursor: 9),
      snapshot,
    );
    expect(s.syncMeta['old']!.dirty, isFalse);
    expect(s.syncConfig!.cursor, 9);
  });

  test('a change this version cannot read holds the cursor', () async {
    File(path).writeAsStringSync(
      jsonEncode({
        'hosts': [],
        'snippets': [],
        'sync': {'server': 'http://s', 'email': 'e', 'cursor': 3},
      }),
    );
    final s = await AppState.load(path: path);
    SyncItem item(String id, String data) => SyncItem(
      id: id,
      kind: 'host',
      data: data,
      updatedAt: 5,
      deleted: false,
      dirty: false,
    );
    s.applySyncRound(
      SyncRound(
        apply: [
          item('web', jsonEncode(host('web'))),
          item('new', jsonEncode(host('new', auth: 'from-the-future'))),
        ],
        pushed: const [],
        cursor: 9,
      ),
      s.syncSnapshot(),
    );
    expect(s.hosts.map((h) => h.id), ['web']);
    expect(s.syncConfig!.cursor, 3);
  });

  test('a locked keychain at launch does not sign out of sync', () async {
    File(path).writeAsStringSync(
      jsonEncode({
        'hosts': [host('web')],
        'snippets': [],
        'syncMeta': {},
        'tombstones': {'gone': 7},
        'sync': {'server': 'http://s', 'email': 'e', 'cursor': 3},
      }),
    );
    final s = await AppState.load(path: path);
    final sync = SyncService(s, secrets: LockedSecrets(), auto: false);
    await sync.restore();
    expect(sync.signedIn, isFalse);
    expect(sync.status, SyncStatus.error);
    expect(s.syncConfig?.cursor, 3);
    expect(s.tombstones, {'gone': 7});
  });

  test('trusted server keys are kept by address', () async {
    final s = await AppState.load(path: path);
    s.trustHostKey('Web.LAN', 22, 'ssh-ed25519 AAAA1');
    s.trustHostKey('web.lan', 2222, 'ssh-ed25519 AAAA2');
    final again = await AppState.load(path: path);
    expect(again.knownHosts.keys, ['web.lan', '[web.lan]:2222']);
    expect(again.hostKey('web.lan', 22), 'ssh-ed25519 AAAA1');
    expect(again.hostKey('web.lan', 2222), 'ssh-ed25519 AAAA2');
    expect(again.hostKey('web.lan', 2200), isNull);
  });

  test('only a leading ~ or ~/ is the home directory', () {
    final home = expandHome('~');
    expect(expandHome('~/.ssh/id'), '$home/.ssh/id');
    expect(expandHome('~bob/id'), '~bob/id');
    expect(expandHome('/abs/id'), '/abs/id');
  });

  group('ssh config', () {
    var n = 0;
    List<Host> parse(String text) =>
        parseSshConfig(text, newId: () => '${n++}');

    test('reads key=value lines with spaces in the value', () {
      final h = parse('''
Host web
  HostName = web.example.com
  Port=2222
  LocalForward=8080 localhost:80
''').single;
      expect(h.hostname, 'web.example.com');
      expect(h.port, 2222);
      expect(h.forwards, ['L 8080 localhost:80']);
    });

    test('ignores a port out of range', () {
      expect(parse('Host web\n  Port 99999\n').single.port, 22);
    });
  });
}
