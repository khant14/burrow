import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:material_ui/material_ui.dart';

import '../../src/rust/api/ssh.dart';
import '../../state/app_state.dart';
import '../../state/health.dart';
import '../../state/sync.dart';
import '../../state/workspace.dart';
import 'art.dart';
import '../theme.dart';

/// Gives widgets access to app state without a state-management package.
class Scope extends InheritedWidget {
  const Scope({
    super.key,
    required this.app,
    required this.workspace,
    required this.health,
    required this.sync,
    required super.child,
  });
  final AppState app;
  final Workspace workspace;
  final HealthMonitor health;
  final SyncService sync;

  static Scope of(BuildContext context) =>
      context.dependOnInheritedWidgetOfExactType<Scope>()!;

  @override
  bool updateShouldNotify(Scope old) =>
      app != old.app || workspace != old.workspace;
}

// Layout and shortcut choices follow the target platform rather than the host
// OS, so they agree with the rest of Flutter (and tests can pick a platform).
bool get isMac => defaultTargetPlatform == TargetPlatform.macOS;

/// iPad and Mac share the ⌘ shortcut layer.
bool get isApple => isMac || defaultTargetPlatform == TargetPlatform.iOS;
String get modKey => isApple ? '⌘' : 'Ctrl+Shift+';

/// True while the app's shortcut modifier is held (⌘ on macOS, Ctrl+Shift elsewhere).
/// Terminals ignore these keys so app shortcuts never leak into the shell.
bool get appModifierPressed {
  final k = HardwareKeyboard.instance;
  return isApple ? k.isMetaPressed : (k.isControlPressed && k.isShiftPressed);
}

/// Matched by physical key, since Shift changes the logical key (Shift+, is "<").
final _appKeys = {
  PhysicalKeyboardKey.keyK,
  PhysicalKeyboardKey.keyT,
  PhysicalKeyboardKey.keyD,
  PhysicalKeyboardKey.keyW,
  PhysicalKeyboardKey.keyN,
  PhysicalKeyboardKey.keyB,
  PhysicalKeyboardKey.comma,
  PhysicalKeyboardKey.digit1,
  PhysicalKeyboardKey.digit2,
  PhysicalKeyboardKey.digit3,
  PhysicalKeyboardKey.digit4,
  PhysicalKeyboardKey.digit5,
  PhysicalKeyboardKey.digit6,
  PhysicalKeyboardKey.digit7,
  PhysicalKeyboardKey.digit8,
  PhysicalKeyboardKey.digit9,
};

/// App shortcuts (palette, split, close, tab switch). Other ⌘ keys such as copy and paste reach the terminal.
bool isAppShortcut(KeyEvent e) =>
    appModifierPressed && _appKeys.contains(e.physicalKey);

class StatusDot extends StatelessWidget {
  const StatusDot(this.status, {super.key, this.size = 7});
  final SessionStatus? status;
  final double size;

  @override
  Widget build(BuildContext context) {
    final c = context.c;
    final color = switch (status) {
      SessionStatus.connected => c.success,
      SessionStatus.connecting => c.accent,
      SessionStatus.failed => c.danger,
      SessionStatus.closed || null => c.faint,
    };
    final label = switch (status) {
      SessionStatus.connected => 'Connected',
      SessionStatus.connecting => 'Connecting',
      SessionStatus.failed => 'Connection failed',
      SessionStatus.closed => 'Closed',
      null => 'Not connected',
    };
    return Semantics(
      label: label,
      child: AnimatedContainer(
        duration: kFast,
        width: size,
        height: size,
        decoration: BoxDecoration(
          color: status == null ? Colors.transparent : color,
          shape: BoxShape.circle,
          border: status == null
              ? Border.all(color: c.faint, width: 1.2)
              : null,
          boxShadow: status == SessionStatus.connected
              ? [BoxShadow(color: color.withValues(alpha: 0.45), blurRadius: 6)]
              : null,
        ),
      ),
    );
  }
}

/// A row that highlights on hover, used in the sidebar and palette.
class HoverRow extends StatefulWidget {
  const HoverRow({
    super.key,
    required this.child,
    this.onTap,
    this.onSecondaryTapDown,
    this.onLongPressStart,
    this.selected = false,
    this.padding = const EdgeInsets.symmetric(horizontal: 10, vertical: 7),
    this.radius = 6,
  });
  final Widget child;
  final VoidCallback? onTap;
  final GestureTapDownCallback? onSecondaryTapDown;
  final GestureLongPressStartCallback? onLongPressStart;
  final bool selected;
  final EdgeInsets padding;
  final double radius;

  @override
  State<HoverRow> createState() => _HoverRowState();
}

class _HoverRowState extends State<HoverRow> {
  bool _hover = false;

  @override
  Widget build(BuildContext context) {
    final c = context.c;
    return Semantics(
      button: widget.onTap != null,
      selected: widget.selected,
      child: MouseRegion(
        cursor: SystemMouseCursors.click,
        onEnter: (_) => setState(() => _hover = true),
        onExit: (_) => setState(() => _hover = false),
        child: GestureDetector(
          behavior: HitTestBehavior.opaque,
          onTap: widget.onTap,
          onSecondaryTapDown: widget.onSecondaryTapDown,
          onLongPressStart: widget.onLongPressStart,
          child: AnimatedContainer(
            duration: kFast,
            padding: widget.padding,
            decoration: BoxDecoration(
              color: widget.selected
                  ? c.hover
                  : (_hover
                        ? c.hover.withValues(alpha: 0.6)
                        : Colors.transparent),
              borderRadius: BorderRadius.circular(widget.radius),
            ),
            child: widget.child,
          ),
        ),
      ),
    );
  }
}

class Kbd extends StatelessWidget {
  const Kbd(this.label, {super.key});
  final String label;

  @override
  Widget build(BuildContext context) {
    final c = context.c;
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
      decoration: BoxDecoration(
        color: c.raised,
        borderRadius: BorderRadius.circular(4),
        border: Border.all(color: c.border),
      ),
      child: Text(
        label,
        style: TextStyle(
          fontSize: 11,
          color: c.muted,
          fontWeight: FontWeight.w500,
        ),
      ),
    );
  }
}

class SectionLabel extends StatelessWidget {
  const SectionLabel(this.text, {super.key});
  final String text;

  @override
  Widget build(BuildContext context) => Padding(
    padding: const EdgeInsets.fromLTRB(10, 16, 10, 6),
    child: Text(
      text.toUpperCase(),
      style: TextStyle(
        fontSize: 10.5,
        letterSpacing: 0.8,
        fontWeight: FontWeight.w600,
        color: context.c.faint,
      ),
    ),
  );
}

/// Fades a dialog in quickly, with no scale or bounce.
Future<T?> showFadeDialog<T>(
  BuildContext context,
  WidgetBuilder builder, {
  Alignment align = Alignment.center,
}) {
  return showGeneralDialog<T>(
    context: context,
    barrierDismissible: true,
    barrierLabel: 'Close',
    barrierColor: Colors.black.withValues(alpha: 0.45),
    transitionDuration: kFast,
    pageBuilder: (ctx, _, _) => Align(alignment: align, child: builder(ctx)),
    transitionBuilder: (_, anim, _, child) => FadeTransition(
      opacity: CurvedAnimation(parent: anim, curve: Curves.easeOut),
      child: child,
    ),
  );
}

/// A dialog surface that fits narrow windows, large text and an open on-screen
/// keyboard: never wider than the screen, kept above the keyboard, and
/// scrolling instead of overflowing when taller than the space left.
Widget dialogCard(
  BuildContext ctx, {
  required List<Widget> children,
  double width = 400,
}) {
  final c = ctx.c;
  final screen = MediaQuery.sizeOf(ctx);
  final keyboard = MediaQuery.viewInsetsOf(ctx);
  return Material(
    type: MaterialType.transparency,
    child: Padding(
      padding: const EdgeInsets.all(16) + keyboard,
      child: ConstrainedBox(
        constraints: BoxConstraints(
          maxWidth: (screen.width - 32).clamp(0, width),
          maxHeight: (screen.height - 32 - keyboard.vertical).clamp(
            0,
            double.infinity,
          ),
        ),
        child: Container(
          decoration: BoxDecoration(
            color: c.raised,
            borderRadius: BorderRadius.circular(12),
            border: Border.all(color: c.border),
          ),
          child: SingleChildScrollView(
            padding: const EdgeInsets.all(20),
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: children,
            ),
          ),
        ),
      ),
    ),
  );
}

/// Asks before doing something that can't be undone. True means go ahead.
Future<bool> confirm(
  BuildContext context, {
  required String title,
  required String body,
  required String action,
  bool danger = false,
}) async {
  final ok = await showFadeDialog<bool>(context, (ctx) {
    final c = ctx.c;
    return dialogCard(
      ctx,
      children: [
        Heading(title, size: 20),
        const SizedBox(height: 8),
        Text(body, style: TextStyle(fontSize: 12.5, color: c.muted)),
        const SizedBox(height: 18),
        OverflowBar(
          alignment: MainAxisAlignment.end,
          overflowAlignment: OverflowBarAlignment.end,
          spacing: 8,
          overflowSpacing: 8,
          children: [
            TextButton(
              onPressed: () => Navigator.pop(ctx, false),
              child: const Text('Cancel'),
            ),
            FilledButton(
              style: danger
                  ? FilledButton.styleFrom(
                      backgroundColor: c.danger,
                      foregroundColor: Colors.white,
                    )
                  : null,
              onPressed: () => Navigator.pop(ctx, true),
              child: Text(action),
            ),
          ],
        ),
      ],
    );
  });
  return ok ?? false;
}

/// Asks for a secret that Burrow keeps in memory for this session only.
Future<String?> askSecret(
  BuildContext context, {
  required String title,
  required String message,
  required String hint,
}) {
  final ctrl = TextEditingController();
  return showFadeDialog<String>(context, (ctx) {
    final c = ctx.c;
    return dialogCard(
      ctx,
      width: 360,
      children: [
        Heading(title, size: 20),
        const SizedBox(height: 4),
        Text(message, style: TextStyle(fontSize: 12.5, color: c.muted)),
        const SizedBox(height: 16),
        TextField(
          controller: ctrl,
          autofocus: true,
          obscureText: true,
          decoration: InputDecoration(hintText: hint),
          onSubmitted: (v) => Navigator.pop(ctx, v),
        ),
        const SizedBox(height: 16),
        OverflowBar(
          alignment: MainAxisAlignment.end,
          overflowAlignment: OverflowBarAlignment.end,
          spacing: 8,
          overflowSpacing: 8,
          children: [
            TextButton(
              onPressed: () => Navigator.pop(ctx),
              child: const Text('Cancel'),
            ),
            FilledButton(
              onPressed: () => Navigator.pop(ctx, ctrl.text),
              child: const Text('Open tunnel'),
            ),
          ],
        ),
      ],
    );
  });
}

Future<String?> askPassword(BuildContext context, String address) => askSecret(
  context,
  title: 'Knock knock',
  message: 'Password for $address. Burrow keeps it for this session only.',
  hint: 'Password',
);

Future<String?> askPassphrase(BuildContext context, String host) => askSecret(
  context,
  title: 'Unlock the key',
  message:
      'The private key for $host is locked with a passphrase. Burrow keeps '
      'it for this session only.',
  hint: 'Passphrase',
);

/// Shows a server's key before Burrow signs in to it: on a first visit, or
/// when it has changed. True means trust it.
Future<bool> askTrustHostKey(
  BuildContext context,
  String name,
  HostKey key,
) async {
  final ok = await showFadeDialog<bool>(context, (ctx) {
    final c = ctx.c;
    final mono = TextStyle(fontFamily: kMono, fontSize: 12, color: c.text);
    return dialogCard(
      ctx,
      width: 440,
      children: [
        Heading(
          key.changed ? "$name's key has changed" : 'First visit to $name',
          size: 20,
        ),
        const SizedBox(height: 8),
        Text(
          key.changed
              ? 'The server answered with a different key than last time. '
                    'Someone may be intercepting the connection, or the server '
                    'was reinstalled or given new keys. Only trust the new key '
                    'if you know why it changed.'
              : "This device hasn't connected to this server before. To be "
                    "sure it's yours, check that the fingerprint below matches "
                    'what the server prints for:',
          style: TextStyle(fontSize: 12.5, color: c.muted),
        ),
        if (!key.changed) ...[
          const SizedBox(height: 6),
          SelectableText(
            'ssh-keygen -lf /etc/ssh/ssh_host_${key.kind.toLowerCase()}_key.pub',
            style: mono.copyWith(color: c.muted),
          ),
        ],
        const SizedBox(height: 14),
        Container(
          padding: const EdgeInsets.all(12),
          decoration: BoxDecoration(
            color: c.bg,
            borderRadius: BorderRadius.circular(8),
            border: Border.all(color: key.changed ? c.danger : c.border),
          ),
          child: SelectableText('${key.kind}  ${key.fingerprint}', style: mono),
        ),
        const SizedBox(height: 18),
        OverflowBar(
          alignment: MainAxisAlignment.end,
          overflowAlignment: OverflowBarAlignment.end,
          spacing: 8,
          overflowSpacing: 8,
          children: [
            TextButton(
              onPressed: () => Navigator.pop(ctx, false),
              child: const Text('Cancel'),
            ),
            FilledButton(
              style: key.changed
                  ? FilledButton.styleFrom(
                      backgroundColor: c.danger,
                      foregroundColor: Colors.white,
                    )
                  : null,
              onPressed: () => Navigator.pop(ctx, true),
              child: Text(
                key.changed ? 'Trust the new key' : 'Trust and connect',
              ),
            ),
          ],
        ),
      ],
    );
  });
  return ok ?? false;
}

/// Inline server health: latency and a tiny history, or "unreachable".
class HealthBadge extends StatelessWidget {
  const HealthBadge(this.hostId, {super.key, this.spark = true});
  final String hostId;
  final bool spark;

  @override
  Widget build(BuildContext context) {
    final h = Scope.of(context).health;
    final c = context.c;
    return ListenableBuilder(
      listenable: h,
      builder: (context, _) {
        if (!h.checked(hostId)) return const SizedBox.shrink();
        final ms = h.latest(hostId);
        return Semantics(
          label: ms == null ? 'Unreachable' : 'Latency $ms milliseconds',
          excludeSemantics: true,
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              if (spark && h.samples(hostId).whereType<int>().length > 1) ...[
                Sparkline(h.samples(hostId)),
                const SizedBox(width: 6),
              ],
              Text(
                ms == null ? 'down' : '$ms ms',
                style: TextStyle(
                  fontFamily: kMono,
                  fontSize: 10.5,
                  color: ms == null
                      ? c.danger
                      : (ms > 150 ? c.accent : c.faint),
                ),
              ),
            ],
          ),
        );
      },
    );
  }
}

/// Display heading in Fraunces, the Burrow voice.
class Heading extends StatelessWidget {
  const Heading(
    this.text, {
    super.key,
    this.size = 24,
    this.align,
    this.maxLines,
  });
  final String text;
  final double size;
  final TextAlign? align;
  final int? maxLines;

  @override
  Widget build(BuildContext context) => Semantics(
    header: true,
    child: Text(
      text,
      textAlign: align,
      maxLines: maxLines,
      overflow: maxLines == null ? null : TextOverflow.ellipsis,
      style: TextStyle(
        fontFamily: kDisplay,
        fontSize: size,
        fontWeight: FontWeight.w600,
        height: 1.15,
        letterSpacing: -0.2,
        color: context.c.text,
      ),
    ),
  );
}
