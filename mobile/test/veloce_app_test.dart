import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';
import 'package:veloce_mobile/main.dart';
import 'package:veloce_mobile/src/models/veloce_models.dart';
import 'package:veloce_mobile/src/screens/receive_tab.dart';
import 'package:veloce_mobile/src/screens/send_tab.dart';
import 'package:veloce_mobile/src/services/platform_service.dart';
import 'package:veloce_mobile/src/state/veloce_controller.dart';
import 'package:veloce_mobile/src/theme/veloce_themes.dart';
import 'package:veloce_mobile/src/utils/device_name.dart';
import 'package:veloce_mobile/src/utils/formatters.dart';
import 'package:veloce_mobile/src/utils/text_clip.dart';
import 'package:veloce_mobile/src/widgets/connection_badge.dart';
import 'package:veloce_mobile/src/widgets/settings_sheet.dart';
import 'package:veloce_mobile/src/widgets/transfer_card.dart';

class FakeRustBridge implements VeloceRustBridge {
  final StreamController<AppEngineEvent> events = StreamController.broadcast();
  final List<String> pausedIds = [];
  final List<String> resumedIds = [];
  final List<String> joinedCodes = [];
  bool resumeAvailable = true;
  final List<String> acceptedIds = [];
  List<String>? lastSentPaths;
  List<String>? lastWebSendPaths;
  String? lastWebSendText;
  String? lastWebPin;
  String? lastWebReceiveOutputDir;
  int webDropStopCount = 0;

  @override
  Future<void> initRuntime() async {}

  @override
  Future<AppNodeInfo> initMobileEngine({
    required String deviceName,
    required String downloadDir,
    required List<String> relayAddrs,
    required AppTransferProfile profile,
    required List<String> overrideLanAddrs,
    String? identityKeyPath,
  }) async {
    return AppNodeInfo(
      nodeId: 'testnodeid',
      shortId: 'testnode',
      deviceName: deviceName,
      listenAddr: '0.0.0.0:5555',
      listenPort: 5555,
      defaultDownloadDir: downloadDir,
    );
  }

  @override
  Stream<AppEngineEvent> subscribeEvents() => events.stream;

  @override
  Future<AppStartSessionResult> startSession({
    required List<String> paths,
    String? targetPeerNodeId,
    required List<String> relayHints,
  }) async {
    lastSentPaths = paths;
    return const AppStartSessionResult(
      transferId: 'tr1',
      ticketCode: 'veloce1testcode',
      qrUri: 'veloce://veloce1testcode',
      totalSize: 2048,
      totalChunks: 2,
      chunkSize: 1024,
      fileCount: 1,
      files: [AppFileSummary(relativePath: 'photo.jpg', size: 2048)],
    );
  }

  @override
  Future<AppJoinSessionResult> joinSession({
    required String ticketCode,
    String? outputDir,
    int? parallelStreams,
  }) async {
    joinedCodes.add(ticketCode);
    return const AppJoinSessionResult(
      transferId: 'tr2',
      totalSize: 4096,
      fileCount: 1,
    );
  }

  @override
  AppTicketPreview parseTicket({required String ticketCode}) {
    return const AppTicketPreview(
      transferId: 'tr2',
      senderNodeId: 'senderfull',
      senderShortId: 'sender12',
      totalSize: 4096,
      fileCount: 1,
      directAddrs: ['192.168.1.5:5555'],
      relayHints: ['relay.veloce.dev:7878'],
      merkleRootHex: 'deadbeef',
    );
  }

  @override
  List<AppPeer> listLocalPeers() => const [];

  @override
  void acceptIncomingTransfer({required String transferId, String? outputDir}) {
    acceptedIds.add(transferId);
  }

  @override
  void rejectIncomingTransfer({required String transferId, String? reason}) {}

  @override
  bool pauseTransfer({required String transferId}) {
    pausedIds.add(transferId);
    events.add(AppEventTransferPaused(transferId: transferId, direction: 'receive'));
    return true;
  }

  @override
  Future<bool> resumeTransfer({required String transferId}) async {
    resumedIds.add(transferId);
    if (!resumeAvailable) return false;
    events.add(AppEventTransferResumed(transferId: transferId, direction: 'receive'));
    return true;
  }

  @override
  bool cancelTransfer({required String transferId}) => true;

  @override
  Future<AppWebDropInfo> startWebSend({
    required List<String> paths,
    String? text,
    String? pin,
  }) async {
    lastWebSendPaths = paths;
    lastWebSendText = text;
    lastWebPin = pin;
    return AppWebDropInfo(
      sessionId: 'web-send-test',
      mode: 'send',
      url: 'http://192.168.1.42:49152/deadbeef',
      alternateUrls: const ['http://10.0.0.5:49152/deadbeef'],
      port: 49152,
      pin: pin,
      fileCount: paths.length,
      totalSize: paths.isEmpty ? 0 : 2048,
      files: [
        for (final p in paths)
          AppFileSummary(relativePath: p.split('/').last, size: 2048),
      ],
    );
  }

  @override
  Future<AppWebDropInfo> startWebReceive({
    String? outputDir,
    String? pin,
  }) async {
    lastWebReceiveOutputDir = outputDir;
    lastWebPin = pin;
    return AppWebDropInfo(
      sessionId: 'web-recv-test',
      mode: 'receive',
      url: 'http://192.168.1.42:49153/cafebabe',
      alternateUrls: const [],
      port: 49153,
      pin: pin,
      fileCount: 0,
      totalSize: 0,
      files: const [],
    );
  }

  @override
  bool stopWebDrop() {
    webDropStopCount++;
    return true;
  }

  @override
  void shutdown() {
    unawaited(events.close());
  }
}

class RecordingPlatformService extends VelocePlatformService {
  final List<List<String>> exportedBatches = [];
  final List<String?> exportedTreeUris = [];
  final List<String> releasedUris = [];
  int foregroundStartCount = 0;
  int foregroundStopCount = 0;
  PickedSaveFolder? nextPickedFolder;
  String? detectedDeviceName;

  @override
  Future<void> startForegroundTransferService({
    required String title,
    required String body,
  }) async {
    foregroundStartCount++;
  }

  @override
  Future<void> stopForegroundTransferService() async {
    foregroundStopCount++;
  }

  @override
  Future<String?> getDetectedDeviceName() async => detectedDeviceName;

  @override
  Future<PickedSaveFolder?> pickCustomSaveFolder() async => nextPickedFolder;

  @override
  Future<void> releaseCustomSaveFolder(String uri) async {
    releasedUris.add(uri);
  }

  @override
  Future<List<String>> exportToPublicDownloads(
    List<String> sourcePaths, {
    String? customTreeUri,
    String? customDisplayPath,
    String? stagingRoot,
  }) async {
    exportedBatches.add(sourcePaths);
    exportedTreeUris.add(customTreeUri);
    final base = (customDisplayPath != null && customDisplayPath.isNotEmpty)
        ? customDisplayPath
        : 'Download/Veloce';
    return sourcePaths
        .map((p) => '$base/${p.split('/').last}')
        .toList(growable: false);
  }

  @override
  Future<List<ExportedFileEntry>> exportToPublicDownloadsWithUris(
    List<String> sourcePaths, {
    String? customTreeUri,
    String? customDisplayPath,
    String? stagingRoot,
  }) async {
    final paths = await exportToPublicDownloads(
      sourcePaths,
      customTreeUri: customTreeUri,
      customDisplayPath: customDisplayPath,
      stagingRoot: stagingRoot,
    );
    return paths
        .map(
          (p) => ExportedFileEntry(
            displayPath: p,
            openUri: 'content://veloce.test/${p.split('/').last}',
          ),
        )
        .toList(growable: false);
  }
}

class AppTransferPlatformService extends RecordingPlatformService {
  final exportReady = Completer<void>();
  final installRequests = <({String source, bool isBundle})>[];

  @override
  bool get supportsAppTransfers => true;

  @override
  Future<List<InstalledApp>> listInstalledApps() async => const [
        InstalledApp(packageName: 'dev.example', label: 'Example App'),
      ];

  @override
  Future<String> prepareApp(String packageName) async =>
      '/cache/apps/$packageName.apk';

  @override
  Future<void> installApp(String source, {required bool isBundle}) async {
    installRequests.add((source: source, isBundle: isBundle));
  }

  @override
  Future<List<ExportedFileEntry>> exportToPublicDownloadsWithUris(
    List<String> sourcePaths, {
    String? customTreeUri,
    String? customDisplayPath,
    String? stagingRoot,
  }) async {
    await exportReady.future;
    return super.exportToPublicDownloadsWithUris(
      sourcePaths,
      customTreeUri: customTreeUri,
      customDisplayPath: customDisplayPath,
      stagingRoot: stagingRoot,
    );
  }
}

class StreamingDocumentsPlatformService extends RecordingPlatformService {
  static const uri = 'content://documents/large-file';
  static const reference = 'veloce-document:1/large-file.bin';
  final List<String> openedUris = [];
  final List<String> releasedReferences = [];

  @override
  bool get supportsDocumentStreaming => true;

  @override
  Future<List<PickedSendDocument>> pickSendDocuments({required bool media}) async =>
      const [PickedSendDocument(uri: uri, name: 'large-file.bin')];

  @override
  Future<List<String>> openSendDocuments(List<String> uris) async {
    openedUris.addAll(uris);
    return [reference];
  }

  @override
  Future<void> releaseSendDocuments(List<String> references) async {
    releasedReferences.addAll(references);
  }
}

void main() {
  test('Android document selection opens the source only when sending', () async {
    final platform = StreamingDocumentsPlatformService();
    final bridge = FakeRustBridge();
    final controller = VeloceController(
      bridge: bridge,
      platformService: platform,
      enableWakelock: false,
    );
    addTearDown(controller.dispose);

    final documents = await controller.pickSendDocuments(media: false);
    controller.addSelectedPaths(documents);
    expect(controller.selectedDocumentName(documents.single), 'large-file.bin');
    expect(platform.openedUris, isEmpty);

    expect(await controller.startSession(documents, targetPeerNodeId: 'peer'), isTrue);
    expect(platform.openedUris, [StreamingDocumentsPlatformService.uri]);
    expect(bridge.lastSentPaths, [StreamingDocumentsPlatformService.reference]);
    expect(platform.releasedReferences, bridge.lastSentPaths);
  });

  testWidgets('Select Apps adds the chosen Android app to the send queue', (tester) async {
    final controller = VeloceController(
      bridge: FakeRustBridge(),
      platformService: AppTransferPlatformService(),
      enableWakelock: false,
    );
    addTearDown(controller.dispose);
    await tester.pumpWidget(MaterialApp(home: Scaffold(body: SendTab(controller: controller))));

    await tester.tap(find.text('Select Apps'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Example App'));
    await tester.pumpAndSettle();

    expect(controller.selectedPaths, ['/cache/apps/dev.example.apk']);
  });

  test('App install waits for export and opens the matching package URI on request', () async {
    final platform = AppTransferPlatformService();
    final controller = VeloceController(
      bridge: FakeRustBridge(),
      platformService: platform,
      enableWakelock: false,
    );
    addTearDown(controller.dispose);
    controller.handleEngineEvent(const AppEventTransferCompleted(
      transferId: 'app-transfer',
      direction: 'receive',
      totalBytes: 256,
      totalChunks: 1,
      elapsedMs: 10,
      averageSpeedBytesPerSec: 25600,
      outputPaths: ['/private/photo.jpg', '/private/app.APKS', '/private/other.apk'],
    ));

    expect(controller.canInstallTransferApp('app-transfer'), isFalse);
    await controller.installTransferApp('app-transfer', 1);
    platform.exportReady.complete();
    await Future<void>.delayed(Duration.zero);
    expect(platform.installRequests, isEmpty);

    await controller.installTransferApp('app-transfer', 0);
    await controller.installTransferApp('app-transfer', 1);
    await controller.installTransferApp('app-transfer', 2);

    expect(platform.installRequests, [
      (source: 'content://veloce.test/app.APKS', isBundle: true),
      (source: 'content://veloce.test/other.apk', isBundle: false),
    ]);
  });

  test('formatters produce human-readable byte, speed, ETA, and elapsed duration strings', () {
    expect(formatBytes(0), '0 B');
    expect(formatBytes(1024 * 1024), '1.00 MB');
    expect(formatSpeed(10 * 1024 * 1024), '10.0 MB/s');
    expect(formatEta(75), '1m 15s');
    expect(formatDurationMs(420), '420ms');
    expect(formatDurationMs(3460), '3.5s');
    expect(formatDurationMs(75000), '1m 15s');
  });

  testWidgets('ConnectionBadge renders LAN, Direct P2P (UDP), and Relayed labels',
      (tester) async {
    await tester.pumpWidget(
      const MaterialApp(
        home: Scaffold(
          body: Column(
            children: [
              ConnectionBadge(connectionType: 'LAN'),
              ConnectionBadge(connectionType: 'Direct-P2P'),
              ConnectionBadge(connectionType: 'Relayed'),
            ],
          ),
        ),
      ),
    );

    expect(find.text('LAN'), findsOneWidget);
    expect(find.text('Direct P2P (UDP)'), findsOneWidget);
    expect(find.text('Relayed'), findsOneWidget);
  });

  testWidgets('TransferCard invokes Pause and Resume callbacks cleanly', (tester) async {
    var paused = false;
    var resumed = false;

    const activeItem = TransferItem(
      transferId: 'abc',
      label: 'video.mp4',
      direction: 'receive',
      status: TransferStatus.active,
      bytesTransferred: 512 * 1024,
      totalBytes: 1024 * 1024,
      chunksVerified: 1,
      totalChunks: 2,
      speedBytesPerSec: 8 * 1024 * 1024,
      etaSeconds: 2,
      connectionType: 'Direct-P2P',
    );

    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: TransferCard(
            item: activeItem,
            onPause: () => paused = true,
            onResume: () => resumed = true,
            onCancel: () {},
            onRemove: () {},
          ),
        ),
      ),
    );

    await tester.tap(find.byTooltip('Pause transfer'));
    expect(paused, isTrue);

    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: TransferCard(
            item: activeItem.copyWith(status: TransferStatus.paused),
            onPause: () {},
            onResume: () => resumed = true,
            onCancel: () {},
            onRemove: () {},
          ),
        ),
      ),
    );

    await tester.tap(find.byTooltip('Resume transfer'));
    expect(resumed, isTrue);
  });

  test('VeloceController tracks progress, live path upgrades, and pause/resume events',
      () async {
    final fake = FakeRustBridge();
    final ctrl = VeloceController(bridge: fake, enableWakelock: false);

    ctrl.handleEngineEvent(
      const AppEventTransferProgress(
        transferId: 't1',
        direction: 'receive',
        bytesTransferred: 1024,
        totalBytes: 4096,
        chunksVerified: 1,
        totalChunks: 4,
        speedBytesPerSec: 2048,
        etaSeconds: 1.5,
        connectionType: 'Relayed',
      ),
    );
    expect(ctrl.transfers.single.connectionType, 'Relayed');

    ctrl.handleEngineEvent(
      const AppEventConnectionTypeChanged(
        transferId: 't1',
        peerNodeId: 'peer1',
        connectionType: 'Direct-P2P',
      ),
    );
    expect(ctrl.transfers.single.connectionType, 'Direct-P2P');

    ctrl.pauseTransfer('t1');
    expect(fake.pausedIds, ['t1']);
    ctrl.dispose();
  });

  test('VeloceController exports received completed transfers to public Downloads',
      () async {
    final fake = FakeRustBridge();
    final platform = RecordingPlatformService();
    final ctrl = VeloceController(
      bridge: fake,
      platformService: platform,
      enableWakelock: false,
    );

    ctrl.handleEngineEvent(
      const AppEventTransferCompleted(
        transferId: 'rx1',
        direction: 'receive',
        totalBytes: 2048,
        totalChunks: 2,
        elapsedMs: 120,
        averageSpeedBytesPerSec: 17000,
        outputPaths: ['/data/user/0/dev.veloce.p2p/files/Veloce/clip.mp4'],
      ),
    );
    await Future<void>.delayed(Duration.zero);

    expect(platform.exportedBatches, hasLength(1));
    expect(
      ctrl.transfers.single.outputPaths,
      ['Download/Veloce/clip.mp4'],
    );

    // Verify single-item history deletion and bulk clear history.
    expect(ctrl.hasCompletedTransfers, isTrue);
    ctrl.removeTransfer('rx1');
    expect(ctrl.transfers, isEmpty);

    ctrl.handleEngineEvent(
      const AppEventTransferFailed(
        transferId: 'rx2',
        direction: 'receive',
        error: 'could not reach peer directly or via any configured relay',
      ),
    );
    expect(ctrl.transfers, hasLength(1));
    expect(ctrl.actionError, contains('Relay server'));
    ctrl.clearCompletedTransfers();
    expect(ctrl.transfers, isEmpty);
    ctrl.dispose();
  });

  test('VeloceController selects, exports to, and resets custom SAF save folder',
      () async {
    final fake = FakeRustBridge();
    final platform = RecordingPlatformService()
      ..nextPickedFolder = const PickedSaveFolder(
        uri: 'content://com.android.externalstorage.documents/tree/primary%3ADocuments%2FWork',
        displayPath: 'Internal Storage/Documents/Work',
      );
    final ctrl = VeloceController(
      bridge: fake,
      platformService: platform,
      enableWakelock: false,
    );

    final picked = await ctrl.chooseCustomSaveFolder();
    expect(picked, isTrue);
    expect(ctrl.settings.hasCustomSaveFolder, isTrue);
    expect(ctrl.settings.effectiveSaveLabel, 'Internal Storage/Documents/Work');

    ctrl.handleEngineEvent(
      const AppEventTransferCompleted(
        transferId: 'rx_custom',
        direction: 'receive',
        totalBytes: 1024,
        totalChunks: 1,
        elapsedMs: 40,
        averageSpeedBytesPerSec: 25600,
        outputPaths: ['/data/user/0/dev.veloce.p2p/files/Veloce/report.pdf'],
      ),
    );
    await Future<void>.delayed(Duration.zero);

    expect(platform.exportedTreeUris.last, ctrl.settings.customSaveUri);
    expect(
      ctrl.transfers.single.outputPaths,
      ['Internal Storage/Documents/Work/report.pdf'],
    );

    final prevUri = ctrl.settings.customSaveUri;
    await ctrl.resetCustomSaveFolder();
    expect(ctrl.settings.hasCustomSaveFolder, isFalse);
    expect(platform.releasedUris, [prevUri]);
    ctrl.dispose();
  });

  testWidgets('SettingsSheet lets user pick and save custom destination folder',
      (tester) async {
    VeloceSettings? saved;
    VeloceThemeId? previewedTheme;
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: SettingsSheet(
            settings: const VeloceSettings(
              deviceName: 'My Phone',
              relayHost: '',
              exportToDownloads: true,
              themeMode: ThemeMode.dark,
            ),
            onPreviewTheme: (t) => previewedTheme = t,
            onPickSaveFolder: () async => const PickedSaveFolder(
              uri: 'content://tree/custom',
              displayPath: 'Downloads/MyProjects',
            ),
            onSave: (next) => saved = next,
          ),
        ),
      ),
    );

    expect(find.text('Save Destination Folder'), findsOneWidget);
    await tester.ensureVisible(find.text('Choose Folder'));
    await tester.tap(find.text('Choose Folder'));
    await tester.pumpAndSettle();
    expect(find.text('Downloads/MyProjects'), findsOneWidget);

    await tester.ensureVisible(find.text('Nord Frost'));
    await tester.tap(find.text('Nord Frost'));
    await tester.pumpAndSettle();
    expect(previewedTheme, VeloceThemeId.nord);

    await tester.ensureVisible(find.text('Save & Apply'));
    await tester.tap(find.text('Save & Apply'));
    await tester.pumpAndSettle();
    expect(saved?.customSaveUri, 'content://tree/custom');
    expect(saved?.customSaveLabel, 'Downloads/MyProjects');
    expect(saved?.effectiveThemeId, VeloceThemeId.nord);
  });

  testWidgets('TransferCard displays chunk elapsed time while active and Took duration when done',
      (tester) async {
    const activeItem = TransferItem(
      transferId: 'act1',
      label: 'archive.tar',
      direction: 'send',
      status: TransferStatus.active,
      bytesTransferred: 512 * 1024,
      totalBytes: 1024 * 1024,
      chunksVerified: 2,
      totalChunks: 4,
      speedBytesPerSec: 12 * 1024 * 1024,
      etaSeconds: 1,
      elapsedMs: 1800,
      connectionType: 'LAN',
    );
    const doneItem = TransferItem(
      transferId: 'done1',
      label: 'archive.tar',
      direction: 'send',
      status: TransferStatus.completed,
      bytesTransferred: 1024 * 1024,
      totalBytes: 1024 * 1024,
      chunksVerified: 4,
      totalChunks: 4,
      speedBytesPerSec: 12 * 1024 * 1024,
      etaSeconds: 0,
      elapsedMs: 2400,
      connectionType: 'LAN',
    );

    await tester.pumpWidget(
      MaterialApp(
        theme: buildVeloceTheme(VeloceThemeId.midnight),
        home: Scaffold(
          body: Column(
            children: [
              TransferCard(
                item: activeItem,
                onPause: () {},
                onResume: () {},
                onCancel: () {},
                onRemove: () {},
              ),
              TransferCard(
                item: doneItem,
                onPause: () {},
                onResume: () {},
                onCancel: () {},
                onRemove: () {},
              ),
            ],
          ),
        ),
      ),
    );

    expect(find.text('1.8s'), findsOneWidget);
    expect(find.text('Took 2.4s'), findsOneWidget);
  });

  test('device name helpers map Apple/Android models and detect legacy placeholders', () {
    expect(mapAppleModelIdentifier('iPhone16,2'), 'iPhone 15 Pro Max');
    expect(mapAppleModelIdentifier('iPhone17,1'), 'iPhone 16 Pro');
    expect(mapAppleModelIdentifier('iPad16,3'), 'iPad Pro 11-inch (M4)');
    expect(mapAppleModelIdentifier('iPhone99,1'), 'iPhone');
    expect(formatManufacturerModel('google', 'Pixel 8 Pro'), 'Pixel 8 Pro');
    expect(formatManufacturerModel('samsung', 'SM-S928B'), 'Samsung SM-S928B');
    expect(formatManufacturerModel('OnePlus', 'OnePlus 12'), 'OnePlus 12');
    expect(isLegacyDefaultDeviceName('Veloce Android'), isTrue);
    expect(isLegacyDefaultDeviceName('Veloce iPhone'), isTrue);
    expect(isLegacyDefaultDeviceName('Galaxy S24 Ultra'), isFalse);
  });

  testWidgets('SettingsSheet edits custom device name and resets to detected model',
      (tester) async {
    VeloceSettings? saved;
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: SettingsSheet(
            settings: const VeloceSettings(
              deviceName: 'Pixel 8 Pro',
              relayHost: '',
              exportToDownloads: true,
            ),
            detectedDeviceName: 'Pixel 8 Pro',
            onSave: (next) => saved = next,
          ),
        ),
      ),
    );

    final nameField = find.widgetWithText(TextField, 'Device Name');
    await tester.enterText(nameField, 'Neel Phone');
    await tester.pumpAndSettle();

    // Reset button appears once edited away from detected model.
    expect(find.byTooltip('Reset to Pixel 8 Pro'), findsOneWidget);

    await tester.ensureVisible(find.text('Save & Apply'));
    await tester.tap(find.text('Save & Apply'));
    await tester.pumpAndSettle();
    expect(saved?.deviceName, 'Neel Phone');
  });

  test('VeloceController migrates legacy default device name to detected hardware model',
      () async {
    TestWidgetsFlutterBinding.ensureInitialized();
    SharedPreferences.setMockInitialValues({
      'veloce.deviceName': 'Veloce Android',
    });
    final fake = FakeRustBridge();
    final platform = RecordingPlatformService()
      ..detectedDeviceName = 'Galaxy S24 Ultra';
    final ctrl = VeloceController(
      bridge: fake,
      platformService: platform,
      enableWakelock: false,
    );

    await ctrl.initialize();
    expect(ctrl.detectedDeviceName, 'Galaxy S24 Ultra');
    expect(ctrl.settings.deviceName, 'Galaxy S24 Ultra');
    expect(ctrl.nodeInfo?.deviceName, 'Galaxy S24 Ultra');

    // Editing to a custom name persists and stays respected across restarts.
    await ctrl.updateSettings(ctrl.settings.copyWith(deviceName: 'Neel S24'));
    expect(ctrl.settings.deviceName, 'Neel S24');
    expect(ctrl.nodeInfo?.deviceName, 'Neel S24');

    ctrl.dispose();

    final ctrl2 = VeloceController(
      bridge: FakeRustBridge(),
      platformService: platform,
      enableWakelock: false,
    );
    await ctrl2.initialize();
    expect(ctrl2.settings.deviceName, 'Neel S24');
    ctrl2.dispose();
  });

  test('text clip helpers identify clips, extract links, and build labels', () {
    expect(isTextClipPath('/tmp/veloce-clip-message.txt'), isFalse);
    expect(isTextClipPath(textClipFilename(newTextClipId())), isTrue);
    expect(isTextClipPath('/tmp/report.txt'), isFalse);
    expect(
      extractFirstHttpUrl('Check out https://github.com/Niloyyy/Veloce!'),
      'https://github.com/Niloyyy/Veloce',
    );
    expect(extractFirstHttpUrl('just plain text'), isNull);
    expect(formatTextClipLabel('https://example.com'), startsWith('Link:'));
    expect(formatTextClipLabel('wifi-pass-123'), startsWith('Text:'));
  });

  test('ordinary documents and mismatched clips are preserved and exported', () async {
    SharedPreferences.setMockInitialValues({});
    final platform = RecordingPlatformService();
    final ctrl = VeloceController(
      bridge: FakeRustBridge(),
      platformService: platform,
      enableWakelock: false,
    );
    addTearDown(ctrl.dispose);
    final dir = await Directory.systemTemp.createTemp('clip_documents_');
    addTearDown(() => dir.delete(recursive: true));
    for (final name in ['veloce-clip-message.txt', textClipFilename(newTextClipId())]) {
      final file = File('${dir.path}/$name');
      await file.writeAsString('ordinary document');
      ctrl.handleEngineEvent(AppEventTransferCompleted(
        transferId: name,
        direction: 'receive',
        totalBytes: 17,
        totalChunks: 1,
        elapsedMs: 10,
        averageSpeedBytesPerSec: 1700,
        outputPaths: [file.path],
      ));
      for (var i = 0; i < 40 && !platform.exportedBatches.any((b) => b.contains(file.path)); i++) {
        await Future<void>.delayed(const Duration(milliseconds: 10));
      }
      expect(await file.readAsString(), 'ordinary document');
      expect(platform.exportedBatches.last, [file.path]);
      expect(ctrl.transfers.firstWhere((t) => t.transferId == name).textContent, isNull);
    }
  });

  test('VeloceController auto-accepts trusted Ed25519 peers and reads received text clips',
      () async {
    TestWidgetsFlutterBinding.ensureInitialized();
    SharedPreferences.setMockInitialValues({});
    final fake = FakeRustBridge();
    final platform = RecordingPlatformService();
    final ctrl = VeloceController(
      bridge: fake,
      platformService: platform,
      enableWakelock: false,
    );

    // 1. Untrusted sender queues an incoming offer for manual approval.
    ctrl.handleEngineEvent(
      const AppEventIncomingOffer(
        transferId: 'offer1',
        senderNodeId: 'trusted_ed25519_key_abc',
        senderShortId: 'trusted1',
        senderName: 'ThinkPad X1',
        fileCount: 1,
        totalSize: 1024,
        files: [AppFileSummary(relativePath: 'notes.pdf', size: 1024)],
        connectionType: 'LAN',
      ),
    );
    expect(ctrl.pendingOffer?.transferId, 'offer1');
    expect(fake.acceptedIds, isEmpty);

    // Accept and pin sender as trusted.
    await ctrl.acceptPendingOffer(trustSender: true);
    expect(fake.acceptedIds, ['offer1']);
    expect(ctrl.isPeerTrusted('trusted_ed25519_key_abc'), isTrue);

    const id = '0123456789abcdef0123456789abcdef';
    const filename = 'veloce-clip-$id.txt';
    // 2. Subsequent offer from the same Ed25519 Node ID auto-accepts immediately!
    ctrl.handleEngineEvent(
      const AppEventIncomingOffer(
        transferId: 'offer2',
        senderNodeId: 'trusted_ed25519_key_abc',
        senderShortId: 'trusted1',
        senderName: 'ThinkPad X1',
        fileCount: 1,
        totalSize: 32,
        files: [AppFileSummary(relativePath: filename, size: 32)],
        connectionType: 'LAN',
      ),
    );
    expect(ctrl.pendingOffer, isNull);
    expect(fake.acceptedIds, ['offer1', 'offer2']);

    // 3. Completing a received text clip reads textContent, cleans temp file, and skips Downloads export.
    final tmpDir = await Directory.systemTemp.createTemp('veloce_clip_test_');
    final clipFile = File('${tmpDir.path}/$filename');
    await clipFile.writeAsString('Veloce-Clip/1 $id\nhttps://veloce.dev/demo');

    ctrl.handleEngineEvent(
      AppEventTransferCompleted(
        transferId: 'offer2',
        direction: 'receive',
        totalBytes: 23,
        totalChunks: 1,
        elapsedMs: 12,
        averageSpeedBytesPerSec: 2048,
        outputPaths: [clipFile.path],
      ),
    );
    for (var i = 0; i < 40; i++) {
      if (ctrl.transfers.firstWhere((t) => t.transferId == 'offer2').textContent != null) {
        break;
      }
      await Future<void>.delayed(const Duration(milliseconds: 25));
    }

    final receivedClip = ctrl.transfers.firstWhere((t) => t.transferId == 'offer2');
    expect(receivedClip.textContent, 'https://veloce.dev/demo');
    expect(receivedClip.outputPaths, isEmpty);
    expect(platform.exportedBatches, isEmpty);
    expect(await clipFile.exists(), isFalse);

    await tmpDir.delete(recursive: true);
    ctrl.dispose();
  });

  testWidgets('TransferCard renders text clip Copy/Open Link and received file Open/Folder actions',
      (tester) async {
    String? openedUrl;
    var openedFile = false;
    var openedFolder = false;

    const clipItem = TransferItem(
      transferId: 'clip1',
      label: 'Received Link: https://github.com/Niloyyy/Veloce',
      direction: 'receive',
      status: TransferStatus.completed,
      bytesTransferred: 34,
      totalBytes: 34,
      chunksVerified: 1,
      totalChunks: 1,
      speedBytesPerSec: 1024,
      etaSeconds: 0,
      elapsedMs: 15,
      connectionType: 'LAN',
      textContent: 'https://github.com/Niloyyy/Veloce',
    );
    const fileItem = TransferItem(
      transferId: 'file1',
      label: 'photo.jpg',
      direction: 'receive',
      status: TransferStatus.completed,
      bytesTransferred: 4096,
      totalBytes: 4096,
      chunksVerified: 1,
      totalChunks: 1,
      speedBytesPerSec: 4096,
      etaSeconds: 0,
      elapsedMs: 25,
      connectionType: 'LAN',
      outputPaths: ['Download/Veloce/photo.jpg'],
      openUris: ['content://media/external/downloads/42'],
    );

    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: SingleChildScrollView(
            child: Column(
              children: [
                TransferCard(
                  item: clipItem,
                  onPause: () {},
                  onResume: () {},
                  onCancel: () {},
                  onRemove: () {},
                  onOpenUrl: (u) => openedUrl = u,
                ),
                TransferCard(
                  item: fileItem,
                  onPause: () {},
                  onResume: () {},
                  onCancel: () {},
                  onRemove: () {},
                  onOpenFile: () => openedFile = true,
                  onOpenFolder: () => openedFolder = true,
                ),
              ],
            ),
          ),
        ),
      ),
    );

    expect(find.text('Copy Text'), findsOneWidget);
    expect(find.text('Open Link'), findsOneWidget);
    await tester.tap(find.text('Open Link'));
    expect(openedUrl, 'https://github.com/Niloyyy/Veloce');

    expect(find.text('Open'), findsOneWidget);
    expect(find.text('Folder'), findsOneWidget);
    await tester.tap(find.text('Open'));
    await tester.tap(find.text('Folder'));
    expect(openedFile, isTrue);
    expect(openedFolder, isTrue);
  });

  test('VeloceController stages files, unselects single file, and previews themes live',
      () async {
    final fake = FakeRustBridge();
    final ctrl = VeloceController(bridge: fake, enableWakelock: false);

    ctrl.addSelectedPaths(['/tmp/A.mp4', '/tmp/B.pdf', '/tmp/C.zip']);
    expect(ctrl.selectedPaths, ['/tmp/A.mp4', '/tmp/B.pdf', '/tmp/C.zip']);

    // Host a global ticket, then unselect mistakenly chosen file C -> invalidates stale ticket.
    await ctrl.startSession(ctrl.selectedPaths);
    expect(ctrl.activeSession, isNotNull);
    ctrl.removeSelectedPath('/tmp/C.zip');
    expect(ctrl.selectedPaths, ['/tmp/A.mp4', '/tmp/B.pdf']);
    expect(ctrl.activeSession, isNull);

    // Live theme preview overrides activeThemeId until cleared or saved.
    expect(ctrl.activeThemeId, VeloceThemeId.obsidian);
    ctrl.previewTheme(VeloceThemeId.emerald);
    expect(ctrl.activeThemeId, VeloceThemeId.emerald);
    ctrl.previewTheme(null);
    expect(ctrl.activeThemeId, VeloceThemeId.obsidian);

    ctrl.clearSelectedPaths();
    expect(ctrl.selectedPaths, isEmpty);
    ctrl.dispose();
  });

  testWidgets('VeloceMobileApp displays IncomingOfferSheet and queues concurrent offers',
      (tester) async {
    final fake = FakeRustBridge();
    final ctrl = VeloceController(bridge: fake, enableWakelock: false);
    addTearDown(ctrl.dispose);

    await tester.pumpWidget(VeloceMobileApp(controller: ctrl));
    await tester.pumpAndSettle();

    ctrl.handleEngineEvent(const AppEventIncomingOffer(
      transferId: 'stream-offer-1',
      senderNodeId: 'sender-a',
      senderShortId: 'sendera1',
      senderName: 'Pixel 9',
      fileCount: 1,
      totalSize: 2048,
      files: [AppFileSummary(relativePath: 'video.mp4', size: 2048)],
      connectionType: 'LAN',
    ));
    ctrl.handleEngineEvent(const AppEventIncomingOffer(
      transferId: 'stream-offer-2',
      senderNodeId: 'sender-b',
      senderShortId: 'senderb1',
      senderName: 'MacBook Air',
      fileCount: 1,
      totalSize: 4096,
      files: [AppFileSummary(relativePath: 'archive.zip', size: 4096)],
      connectionType: 'LAN',
    ));

    await tester.pumpAndSettle();
    expect(find.textContaining('Pixel 9'), findsWidgets);
    expect(ctrl.pendingOffers.length, 2);

    // If the second unaccepted offer disconnects before approval, dismiss cleanly without
    // polluting transfers or setting an error banner.
    ctrl.handleEngineEvent(const AppEventTransferFailed(
      transferId: 'stream-offer-2',
      direction: 'receive',
      error: 'sender disconnected',
    ));
    await tester.pump();
    expect(ctrl.pendingOffers.length, 1);
    expect(ctrl.transfers, isEmpty);
    expect(ctrl.actionError, isNull);
  });

  test('Android background lifecycle preserves active transfers while iOS auto-pauses', () {
    final androidFake = FakeRustBridge();
    final androidPlatform = _BackgroundPlatformService(supportsBackground: true);
    final androidCtrl = VeloceController(
      bridge: androidFake,
      platformService: androidPlatform,
      enableWakelock: false,
    );
    addTearDown(androidCtrl.dispose);

    androidCtrl.handleEngineEvent(const AppEventTransferProgress(
      transferId: 'stream-live',
      direction: 'receive',
      bytesTransferred: 1024,
      totalBytes: 4096,
      chunksVerified: 1,
      totalChunks: 4,
      speedBytesPerSec: 1024,
      etaSeconds: 3,
      elapsedMs: 1000,
      connectionType: 'LAN',
    ));
    androidCtrl.didChangeAppLifecycleState(AppLifecycleState.paused);
    expect(androidFake.pausedIds, isEmpty);

    final iosFake = FakeRustBridge();
    final iosPlatform = _BackgroundPlatformService(supportsBackground: false);
    final iosCtrl = VeloceController(
      bridge: iosFake,
      platformService: iosPlatform,
      enableWakelock: false,
    );
    addTearDown(iosCtrl.dispose);

    iosCtrl.handleEngineEvent(const AppEventTransferProgress(
      transferId: 'indexed-1',
      direction: 'receive',
      bytesTransferred: 1024,
      totalBytes: 4096,
      chunksVerified: 1,
      totalChunks: 4,
      speedBytesPerSec: 1024,
      etaSeconds: 3,
      elapsedMs: 1000,
      connectionType: 'LAN',
    ));
    iosCtrl.didChangeAppLifecycleState(AppLifecycleState.paused);
    expect(iosFake.pausedIds, ['indexed-1']);

    // Stale in-flight progress must not reactivate a paused indexed transfer.
    iosCtrl.handleEngineEvent(const AppEventTransferPaused(
      transferId: 'indexed-1',
      direction: 'receive',
    ));
    iosCtrl.handleEngineEvent(const AppEventTransferProgress(
      transferId: 'indexed-1',
      direction: 'receive',
      bytesTransferred: 2048,
      totalBytes: 4096,
      chunksVerified: 2,
      totalChunks: 4,
      speedBytesPerSec: 1024,
      etaSeconds: 2,
      elapsedMs: 1200,
      connectionType: 'LAN',
    ));
    expect(iosCtrl.transfers.single.status, TransferStatus.paused);
  });

  testWidgets('OS Share Sheet stages shared documents and pre-fills Quick Text on Send tab',
      (tester) async {
    final fake = FakeRustBridge();
    final platform = _ShareSheetPlatformService();
    final ctrl = VeloceController(
      bridge: fake,
      platformService: platform,
      enableWakelock: false,
    );
    addTearDown(ctrl.dispose);

    await tester.pumpWidget(VeloceMobileApp(controller: ctrl));
    await tester.pumpAndSettle();

    // Switch away from Send tab to verify incoming OS share brings user back to Send.
    await tester.tap(find.text('Receive'));
    await tester.pumpAndSettle();

    ctrl.applySharedContent(const SharedIncomingContent(
      documents: [
        PickedSendDocument(uri: 'content://media/video-4k', name: 'vacation_4k.mp4'),
      ],
      text: 'https://veloce.dev/shared-link',
    ));
    await tester.pumpAndSettle();

    expect(ctrl.selectedPaths, ['content://media/video-4k']);
    expect(ctrl.selectedDocumentName('content://media/video-4k'), 'vacation_4k.mp4');
    expect(find.text('vacation_4k.mp4'), findsOneWidget);
    await tester.scrollUntilVisible(
      find.text('https://veloce.dev/shared-link'),
      200,
      scrollable: find.byType(Scrollable).first,
    );
    expect(find.text('https://veloce.dev/shared-link'), findsOneWidget);
  });

  test('Auto-resume recovers transient network drops on peer rediscovery without overriding Pause',
      () async {
    final fake = FakeRustBridge();
    final ctrl = VeloceController(bridge: fake, enableWakelock: false);
    addTearDown(ctrl.dispose);

    // 1. Start a global ticket receive and simulate a transient network failure.
    expect(await ctrl.joinSession('veloce1testcode'), isTrue);
    ctrl.handleEngineEvent(const AppEventTransferFailed(
      transferId: 'tr2',
      direction: 'receive',
      error: 'QUIC connection error: connection lost',
    ));
    expect(fake.resumedIds, isEmpty);

    // Peer reappears on LAN -> automatically resumes from saved checkpoint!
    ctrl.handleEngineEvent(const AppEventPeerDiscovered(
      peer: AppPeer(
        nodeId: 'peer-1',
        shortId: 'peer1',
        deviceName: 'Desktop',
        addresses: ['192.168.1.20:5555'],
        port: 5555,
      ),
    ));
    await Future<void>.delayed(Duration.zero);
    expect(fake.resumedIds, ['tr2']);

    // 2. Explicit user pause must NEVER be auto-resumed on subsequent peer discovery.
    ctrl.pauseTransfer('tr2');
    ctrl.handleEngineEvent(const AppEventPeerDiscovered(
      peer: AppPeer(
        nodeId: 'peer-1',
        shortId: 'peer1',
        deviceName: 'Desktop',
        addresses: ['192.168.1.20:5555'],
        port: 5555,
      ),
    ));
    await Future<void>.delayed(Duration.zero);
    expect(fake.resumedIds, ['tr2']);

    // 3. Transient LAN send drop auto-retries when target peer returns (capped at max 2).
    expect(await ctrl.startSession(['/tmp/movie.mp4'], targetPeerNodeId: 'peer-1'), isTrue);
    fake.lastSentPaths = null;
    ctrl.handleEngineEvent(const AppEventTransferFailed(
      transferId: 'tr1',
      direction: 'send',
      error: 'receiver disconnected',
    ));
    ctrl.handleEngineEvent(const AppEventPeerDiscovered(
      peer: AppPeer(
        nodeId: 'peer-1',
        shortId: 'peer1',
        deviceName: 'Desktop',
        addresses: ['192.168.1.20:5555'],
        port: 5555,
      ),
    ));
    await Future<void>.delayed(Duration.zero);
    expect(fake.lastSentPaths, ['/tmp/movie.mp4']);
  });

  testWidgets('restored downloads request a new code instead of retrying an expired session',
      (tester) async {
    SharedPreferences.setMockInitialValues({});
    final fake = FakeRustBridge();
    VeloceController controller() => VeloceController(
      bridge: fake,
      platformService: RecordingPlatformService(),
      enableWakelock: false,
    );
    final first = controller();
    await first.joinSession('veloce1privatecode');
    first.handleEngineEvent(const AppEventTransferFailed(
      transferId: 'tr2', direction: 'receive', error: 'Disconnected',
    ));
    expect(first.canRetry('tr2'), isTrue);
    await tester.pump();
    final prefs = await SharedPreferences.getInstance();
    expect(prefs.getString('veloce.transferHistory'), isNot(contains('veloce1privatecode')));
    first.dispose();

    final restored = controller();
    addTearDown(restored.dispose);
    await tester.runAsync(restored.initialize);
    expect(restored.canRetry('tr2'), isFalse);
    await tester.pumpWidget(VeloceMobileApp(controller: restored));
    await tester.tap(find.text('Transfers'));
    await tester.pumpAndSettle();
    expect(find.byTooltip('Retry transfer'), findsNothing);
    await tester.tap(find.text('Enter share code again'));
    await tester.pumpAndSettle();
    expect(find.byType(ReceiveTab), findsOneWidget);
    expect(fake.resumedIds, isEmpty);
    expect(fake.joinedCodes, ['veloce1privatecode']);
  });

  test('retry after engine restart rejoins once and reports a missing live session', () async {
    SharedPreferences.setMockInitialValues({});
    final fake = FakeRustBridge();
    final ctrl = VeloceController(
      bridge: fake,
      platformService: RecordingPlatformService(),
      enableWakelock: false,
    );
    addTearDown(ctrl.dispose);
    await ctrl.initialize();
    await ctrl.joinSession('veloce1inmemory');
    const failure = AppEventTransferFailed(
      transferId: 'tr2', direction: 'receive', error: 'Interrupted',
    );
    ctrl.handleEngineEvent(failure);
    await ctrl.updateSettings(ctrl.settings.copyWith(deviceName: 'Restart device'));
    await ctrl.resumeTransfer('tr2');
    expect(fake.joinedCodes, ['veloce1inmemory', 'veloce1inmemory']);
    expect(ctrl.transfers.single.status, TransferStatus.active);
    ctrl.handleEngineEvent(failure);
    fake.resumeAvailable = false;
    await ctrl.resumeTransfer('tr2');
    expect(ctrl.canRetry('tr2'), isFalse);
    expect(ctrl.actionError, contains('share code again'));
    expect(ctrl.transfers.single.status, TransferStatus.failed);
  });

  test('VeloceController Browser Web Drop opens Android documents zero-copy and guards lifecycle',
      () async {
    final fake = FakeRustBridge();
    final platform = StreamingDocumentsPlatformService();
    final ctrl = VeloceController(
      bridge: fake,
      platformService: platform,
      enableWakelock: false,
    );
    addTearDown(ctrl.dispose);

    final picked = await ctrl.pickSendDocuments(media: false);
    ctrl.addSelectedPaths(picked);

    expect(
      await ctrl.startWebSend(
        paths: ctrl.selectedPaths,
        text: 'Check this file',
        pin: '4829',
      ),
      isTrue,
    );
    expect(platform.openedUris, [StreamingDocumentsPlatformService.uri]);
    expect(fake.lastWebSendPaths, [StreamingDocumentsPlatformService.reference]);
    expect(fake.lastWebSendText, 'Check this file');
    expect(fake.lastWebPin, '4829');
    expect(ctrl.activeWebDrop?.isSend, isTrue);
    expect(ctrl.activeWebDrop?.pin, '4829');
    expect(platform.foregroundStartCount, 1);

    // Changing selected files stops stale web send automatically and releases foreground guard.
    ctrl.removeSelectedPath(StreamingDocumentsPlatformService.uri);
    await Future<void>.delayed(Duration.zero);
    expect(ctrl.activeWebDrop, isNull);
    expect(fake.webDropStopCount, 1);
    expect(platform.foregroundStopCount, 1);

    // Web Receive starts with optional PIN and keeps foreground service alive until stopped.
    expect(await ctrl.startWebReceive(pin: '1357'), isTrue);
    expect(ctrl.activeWebDrop?.isReceive, isTrue);
    expect(fake.lastWebPin, '1357');
    expect(platform.foregroundStartCount, 2);

    ctrl.stopWebDrop();
    await Future<void>.delayed(Duration.zero);
    expect(ctrl.activeWebDrop, isNull);
    expect(fake.webDropStopCount, 2);
    expect(platform.foregroundStopCount, 2);
  });

  testWidgets('SendTab renders Browser Web Drop card and Stop control',
      (tester) async {
    tester.view.physicalSize = const Size(600, 1200);
    tester.view.devicePixelRatio = 1.0;
    addTearDown(tester.view.reset);

    final fake = FakeRustBridge();
    final ctrl = VeloceController(bridge: fake, enableWakelock: false);
    addTearDown(ctrl.dispose);

    ctrl.addSelectedPaths(['/tmp/report.pdf']);

    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: AnimatedBuilder(
            animation: ctrl,
            builder: (_, __) => SendTab(controller: ctrl),
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();

    expect(find.text('Browser Link (No App Needed)'), findsOneWidget);
    final startBtn = find.text('Start Browser Link (1)');
    await tester.ensureVisible(startBtn);
    await tester.tap(startBtn);
    await tester.pumpAndSettle();

    expect(find.text('Browser Link Ready'), findsOneWidget);
    expect(find.text('http://192.168.1.42:49152/deadbeef'), findsOneWidget);

    await tester.tap(find.text('Stop'));
    await tester.pumpAndSettle();
    expect(find.text('Browser Link Ready'), findsNothing);
  });

  testWidgets('ReceiveTab renders Browser Web Drop card with PIN and Stop control',
      (tester) async {
    tester.view.physicalSize = const Size(600, 1200);
    tester.view.devicePixelRatio = 1.0;
    addTearDown(tester.view.reset);

    final fake = FakeRustBridge();
    final ctrl = VeloceController(bridge: fake, enableWakelock: false);
    addTearDown(ctrl.dispose);

    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: AnimatedBuilder(
            animation: ctrl,
            builder: (_, __) => ReceiveTab(controller: ctrl),
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();

    await tester.tap(find.byType(Switch));
    await tester.pumpAndSettle();

    final openDropBtn = find.text('Open Browser Drop');
    await tester.ensureVisible(openDropBtn);
    await tester.tap(openDropBtn);
    await tester.pumpAndSettle();

    expect(find.text('Browser Drop Ready'), findsOneWidget);
    expect(find.text('http://192.168.1.42:49153/cafebabe'), findsOneWidget);
    expect(ctrl.activeWebDrop?.pin, isNotNull);

    await tester.tap(find.text('Stop'));
    await tester.pumpAndSettle();
    expect(find.text('Browser Drop Ready'), findsNothing);
  });
}

class _ShareSheetPlatformService extends RecordingPlatformService {
  @override
  bool get supportsDocumentStreaming => true;
}

class _BackgroundPlatformService extends RecordingPlatformService {
  _BackgroundPlatformService({required this.supportsBackground});

  final bool supportsBackground;

  @override
  bool get supportsBackgroundTransferService => supportsBackground;
}
