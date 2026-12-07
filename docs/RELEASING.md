# Releasing Burrow

Store builds need a few things the code alone can't settle: signing keys, which never go in the repo, and declarations that the person publishing has to make.

## Android: signing

Google Play only accepts builds signed with your own upload key. Create one once, and keep it and its passwords somewhere safe outside the repo:

```sh
keytool -genkeypair -v -keystore ~/burrow-upload.jks -alias upload \
  -keyalg RSA -keysize 2048 -validity 10000
```

Then create `apps/client/android/key.properties`:

```properties
storeFile=/Users/you/burrow-upload.jks
storePassword=...
keyAlias=upload
keyPassword=...
```

`storeFile` is absolute, or relative to `apps/client/android/app`. Both files are ignored by git. With them in place, `flutter build appbundle` signs with the upload key. Without `key.properties`, release builds fall back to the debug key so `flutter run --release` still works. The build warns about this, and Google Play refuses such a build. A `key.properties` missing one of its four values stops the build with an error.

## Apple: privacy manifests

`ios/Runner/PrivacyInfo.xcprivacy` and `macos/Runner/PrivacyInfo.xcprivacy` are bundled with the app. They declare no tracking and no collected data, and one required-reason API: file timestamps (`C617.1`, the app's own files; `3B52.1`, key files the user picks). The Rust library calls `fstat` (covered by that entry), `clock_gettime` and `sysctlbyname` (not on Apple's list). Flutter and the plugins ship their own manifests.

Revisit them if the app ever talks to a server the publisher runs. A hosted sync service, for example, would collect each account's email address. That would need declaring here and in the App Store privacy label.

## Apple: export compliance (your call)

App Store Connect asks about encryption for every build until the `ITSAppUsesNonExemptEncryption` key is set in each `Info.plist`. The key isn't set yet on purpose: its value is a legal declaration by whoever publishes the app, so it's left to you.

Facts for that decision:
- Burrow implements encryption itself rather than relying only on Apple's: SSH (russh, with ciphers and keys such as ChaCha20-Poly1305, AES-GCM, Curve25519, Ed25519, ECDSA and RSA), TLS to the sync server (rustls), and end-to-end encryption of synced hosts (XChaCha20-Poly1305, Argon2id, HKDF-SHA256).
- All of them are openly published (IETF and IRTF documents, NIST standards); none are proprietary or secret.
- The source code is public.

The suggestion, which isn't legal advice: set `ITSAppUsesNonExemptEncryption` to `YES`. "No" claims the app uses only exempt encryption, such as Apple's own or encryption only for authentication, and Burrow's SSH and sync encryption go beyond that. Then, in App Store Connect's export compliance questions, choose standard encryption algorithms. The questions also ask whether the app will be on the App Store in France. That needs a French encryption declaration, unless France is left out of the app's availability. Check the current US export rules for mass-market software with standard encryption (EAR Category 5 Part 2) before the first release, or ask someone who knows them.

## Continuous integration

`.github/workflows/ci.yml` runs on pushes to `main` and on pull requests:
- Rust: clippy with warnings as errors, and the tests (the SSH core against an in-process SSH server, the sync server, the sync client).
- Flutter: `dart format`, `flutter analyze` and `flutter test`, including the end-to-end sync test against a real `burrow-server`. CI fails if that test can't find the built server or library, rather than skipping it.

The Rust code isn't laid out with `rustfmt`, so CI doesn't check its formatting.
