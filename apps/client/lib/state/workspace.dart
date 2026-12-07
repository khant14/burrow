import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:material_ui/material_ui.dart';
import 'package:xterm/xterm.dart';

import '../models/host.dart';
import '../src/rust/api/ssh.dart';
import 'app_state.dart';
import 'keys.dart';

enum SessionStatus { connecting, connected, closed, failed }

/// A connection problem, already worded for people.
class ConnectProblem implements Exception {
  const ConnectProblem(this.message);
  final String message;

  @override
  String toString() => message;
}

/// One SSH shell bound to one terminal buffer.
class TerminalSession extends ChangeNotifier {
  TerminalSession(this.host, this._password, {this.askPassphrase}) {
    terminal.onOutput = (data) =>
        _ssh?.write(data: utf8.encode(_applyCtrl(data)));
    terminal.onResize = (w, h, _, _) => _ssh?.resize(cols: w, rows: h);
    connect();
  }

  final Host host;
  final String? _password;

  /// Asks for the passphrase of a locked private key. Null when cancelled.
  final Future<String?> Function()? askPassphrase;

  /// Kept in memory for this session, like the password, so reopening the
  /// tunnel doesn't ask again.
  String? _passphrase;
  final terminal = Terminal(maxLines: 10000);
  final focusNode = FocusNode();
  final id = newId();
  SessionStatus status = SessionStatus.connecting;
  String? error;
  SshSession? _ssh;
  StreamSubscription<String>? _sub;
  bool _dialing = false;

  Future<void> connect() async {
    // "Try again" can be tapped twice before it goes away, and a second dial
    // would open a second shell writing into the same terminal.
    if (_dialing || _ssh != null || _disposed) return;
    _dialing = true;
    error = null;
    _set(SessionStatus.connecting);
    try {
      final ssh = await _dial();
      if (_disposed) return ssh.close();
      _ssh = ssh;
      ssh.resize(cols: terminal.viewWidth, rows: terminal.viewHeight);
      _set(SessionStatus.connected);
      unawaited(_sub?.cancel());
      _sub = ssh
          .output()
          .cast<List<int>>()
          .transform(const Utf8Decoder(allowMalformed: true))
          .listen(
            terminal.write,
            onDone: () {
              _ssh = null;
              _set(SessionStatus.closed);
            },
          );
    } catch (e) {
      error = friendlyError(e.toString());
      _set(SessionStatus.failed);
    } finally {
      _dialing = false;
    }
  }

  Future<SshSession> _dial() async {
    final jump = host.jumpHost?.trim() ?? '';
    if (jump.isNotEmpty) {
      // Going direct could reach a different machine than the one behind the
      // jump host, and hand it these credentials.
      throw ConnectProblem(
        "Burrow can't go through a jump host yet, and this host uses $jump. "
        'Clear it under Advanced in the host settings to connect directly.',
      );
    }
    String? pem, keyPath;
    if (host.auth == AuthMethod.key) {
      try {
        pem = await KeyStore.read(host.id);
      } catch (e) {
        throw ConnectProblem("Couldn't open the keychain for this key. $e");
      }
      if (pem == null) {
        final path = expandHome(host.keyPath?.trim() ?? '');
        // A path from another device (through sync) or from ~/.ssh/config
        // can't be opened where keys live in the keychain.
        if (path.isEmpty || (KeyStore.inKeychain && !File(path).existsSync())) {
          throw const ConnectProblem(
            "There's no private key for this host on this device yet. Add it "
            "in the host's settings.",
          );
        }
        keyPath = path;
      }
    }
    while (true) {
      try {
        return await SshSession.connect(
          target: SshTarget(
            host: host.hostname,
            port: host.port,
            username: host.username,
            password: host.auth == AuthMethod.password ? _password : null,
            keyPath: keyPath,
            keyPem: pem,
            keyPassphrase: _passphrase,
          ),
          cols: terminal.viewWidth,
          rows: terminal.viewHeight,
        );
      } catch (e) {
        final raw = e.toString();
        if (raw.contains('key is encrypted')) {
          final p = await askPassphrase?.call();
          if (p == null || _disposed) {
            throw const ConnectProblem(
              'This private key is locked with a passphrase.',
            );
          }
          _passphrase = p;
          continue;
        }
        if (_passphrase != null && raw.contains('could not load private key')) {
          _passphrase = null;
          throw const ConnectProblem(
            "That passphrase didn't unlock the private key.",
          );
        }
        rethrow;
      }
    }
  }

  void run(String command) => terminal.textInput('$command\r');

  /// Mobile key bar: when set, the next typed character is sent as Ctrl plus that character.
  bool ctrlLatched = false;

  void toggleCtrl() {
    ctrlLatched = !ctrlLatched;
    notifyListeners();
  }

  String _applyCtrl(String data) {
    if (!ctrlLatched || data.length != 1) return data;
    ctrlLatched = false;
    notifyListeners();
    final code = data.toUpperCase().codeUnitAt(0);
    // Ctrl+@..Ctrl+_ map to 0x00..0x1F.
    return code >= 0x40 && code <= 0x5F
        ? String.fromCharCode(code - 0x40)
        : data;
  }

  bool _disposed = false;

  void _set(SessionStatus s) {
    if (_disposed) return;
    status = s;
    notifyListeners();
  }

  @override
  void dispose() {
    _disposed = true;
    focusNode.dispose();
    _sub?.cancel();
    _ssh?.close();
    super.dispose();
  }
}

/// A tab holds one or more panes split side by side.
class WorkspaceTab {
  WorkspaceTab(TerminalSession first) : panes = [first];
  final List<TerminalSession> panes;
  int focused = 0;
  TerminalSession get active => panes[focused];
}

typedef PasswordPrompt = Future<String?> Function(Host host);

class Workspace extends ChangeNotifier {
  final List<WorkspaceTab> tabs = [];
  int activeIndex = 0;

  /// Set by the shell so the workspace can ask for a password.
  PasswordPrompt? askPassword;

  /// Set by the shell so a session can ask for a private key's passphrase.
  PasswordPrompt? askPassphrase;

  WorkspaceTab? get active => tabs.isEmpty ? null : tabs[activeIndex];

  Future<TerminalSession?> _start(Host host) async {
    String? pw;
    if (host.auth == AuthMethod.password) {
      pw = await askPassword?.call(host);
      if (pw == null) return null;
    }
    return TerminalSession(
      host,
      pw,
      askPassphrase: () async => await askPassphrase?.call(host),
    )..addListener(notifyListeners);
  }

  Future<TerminalSession?> open(Host host) async {
    final s = await _start(host);
    if (s == null) return null;
    _addTab(s);
    return s;
  }

  void _addTab(TerminalSession s) {
    tabs.add(WorkspaceTab(s));
    activeIndex = tabs.length - 1;
    _changed();
  }

  /// Splits the active tab, opening [host] (or the active pane's host) beside it.
  Future<void> split([Host? host]) async {
    final tab = active;
    if (tab == null) return;
    final s = await _start(host ?? tab.active.host);
    if (s == null) return;
    // The tab can close while the password is being asked for.
    if (!tabs.contains(tab)) return _addTab(s);
    tab.panes.add(s);
    tab.focused = tab.panes.length - 1;
    _changed();
  }

  void focus(int tab, [int? pane]) {
    if (tab < 0 || tab >= tabs.length) return;
    activeIndex = tab;
    if (pane != null && pane >= 0 && pane < tabs[tab].panes.length) {
      tabs[tab].focused = pane;
    }
    _changed();
  }

  void closeTab(int i) {
    if (i < 0 || i >= tabs.length) return;
    for (final p in tabs.removeAt(i).panes) {
      p.dispose();
    }
    // Closing a tab to the left keeps the same tab in front.
    if (i < activeIndex) activeIndex--;
    activeIndex = activeIndex.clamp(0, tabs.isEmpty ? 0 : tabs.length - 1);
    _changed();
  }

  /// Closes the focused pane, or the tab when it is the last pane.
  void closeActive() {
    final tab = active;
    if (tab == null) return;
    if (tab.panes.length == 1) return closeTab(activeIndex);
    tab.panes.removeAt(tab.focused).dispose();
    tab.focused = tab.focused.clamp(0, tab.panes.length - 1);
    _changed();
  }

  /// Notifies, then moves keyboard focus to the active pane once it is laid out.
  void _changed() {
    notifyListeners();
    WidgetsBinding.instance.addPostFrameCallback(
      (_) => active?.active.focusNode.requestFocus(),
    );
  }

  SessionStatus? statusFor(Host h) {
    SessionStatus? best;
    for (final t in tabs) {
      for (final p in t.panes) {
        if (p.host.id != h.id) continue;
        if (p.status == SessionStatus.connected) return p.status;
        best ??= p.status;
      }
    }
    return best;
  }
}

/// Turns low-level connection errors into something a person can act on.
String friendlyError(String raw) {
  final r = raw.toLowerCase();
  if (r.contains('refused')) {
    return 'Nothing answered on that port. Is SSH running there?';
  }
  if (r.contains('authentication failed')) {
    return "The server didn't accept those credentials.";
  }
  if (r.contains('could not load private key')) {
    return "Couldn't read that private key. Check the key in the host's "
        'settings.';
  }
  if (r.contains('timed out') ||
      r.contains('unreachable') ||
      r.contains('no route')) {
    return 'No way through to that host. Check the address or your network.';
  }
  if (r.contains('failed to lookup') ||
      r.contains('name or service not known') ||
      r.contains('nodename')) {
    return "Couldn't find that host name.";
  }
  return raw;
}
