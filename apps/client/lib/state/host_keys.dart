/// Server keys this device trusts, saved on the first visit the way
/// OpenSSH's known_hosts is. They're kept by address, so two hosts that point
/// at the same server share one.
abstract interface class HostKeyStore {
  /// The key trusted for [host] on [port], in OpenSSH format.
  String? hostKey(String host, int port);
  void trustHostKey(String host, int port, String key);
}

/// Named as in known_hosts: `host` on port 22, `[host]:port` on others.
String knownHostsName(String host, int port) {
  final h = host.trim().toLowerCase();
  return port == 22 ? h : '[$h]:$port';
}

/// Keeps keys for as long as the app runs. For tests.
class MemoryHostKeys implements HostKeyStore {
  final keys = <String, String>{};

  @override
  String? hostKey(String host, int port) => keys[knownHostsName(host, port)];

  @override
  void trustHostKey(String host, int port, String key) =>
      keys[knownHostsName(host, port)] = key;
}
