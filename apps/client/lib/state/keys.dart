import 'package:flutter/foundation.dart';
import 'package:flutter_secure_storage/flutter_secure_storage.dart';

/// Private keys pasted or imported into Burrow, kept in the system keychain.
class KeyStore {
  static const _s = FlutterSecureStorage(
    iOptions: IOSOptions(
      accessibility: KeychainAccessibility.first_unlock_this_device,
    ),
    // The legacy keychain works without a keychain-sharing entitlement.
    mOptions: MacOsOptions(usesDataProtectionKeychain: false),
  );

  /// Where a host's key comes from. The sandboxed Apple apps can't read
  /// ~/.ssh, and an Android app only gets a temporary copy of a picked file,
  /// so there the key is pasted or picked once and kept in the keychain.
  /// Linux and Windows read the key file at its path each time.
  static bool get inKeychain => switch (defaultTargetPlatform) {
    TargetPlatform.linux || TargetPlatform.windows => false,
    _ => true,
  };

  static String _k(String hostId) => 'key:$hostId';

  /// Null when no key is saved. Throws when the keychain can't be read (it is
  /// locked, or access was denied), so that isn't mistaken for a missing key.
  static Future<String?> read(String hostId) => _s.read(key: _k(hostId));

  static Future<void> write(String hostId, String pem) =>
      _s.write(key: _k(hostId), value: pem.trim());

  static Future<void> delete(String hostId) async {
    try {
      await _s.delete(key: _k(hostId));
    } catch (_) {}
  }

  /// Loose check that pasted text is a private key, before saving it.
  static bool looksLikeKey(String text) =>
      text.contains('-----BEGIN') && text.contains('PRIVATE KEY-----');
}
