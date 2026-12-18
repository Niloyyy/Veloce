import 'dart:math';

const int kMaxTextClipBytes = 256 * 1024;
final _clipName = RegExp(r'^veloce-clip-([0-9a-f]{32})\.txt$');

String newTextClipId() {
  final rng = Random.secure();
  return List.generate(16, (_) => rng.nextInt(256).toRadixString(16).padLeft(2, '0')).join();
}

String textClipFilename(String id) => 'veloce-clip-$id.txt';
String textClipHeader(String id) => 'Veloce-Clip/1 $id\n';

String? textClipId(String filePath) =>
    _clipName.firstMatch(filePath.replaceAll('\\', '/').split('/').last)?.group(1);

bool isTextClipPath(String filePath) => textClipId(filePath) != null;

String? extractFirstHttpUrl(String text) {
  final regex = RegExp(r'https?://[^\s<>"{}|\\^`\[\]]+', caseSensitive: false);
  final match = regex.firstMatch(text);
  if (match == null) return null;
  var candidate = match.group(0) ?? '';
  candidate = candidate.replaceFirst(RegExp(r'[),.;!?]+$'), '');
  final uri = Uri.tryParse(candidate);
  if (uri == null || (uri.scheme != 'http' && uri.scheme != 'https')) {
    return null;
  }
  return uri.toString();
}

String formatTextClipLabel(String text, {String? prefix}) {
  final singleLine = text.replaceAll(RegExp(r'\s+'), ' ').trim();
  final short =
      singleLine.length > 40 ? '${singleLine.substring(0, 40)}…' : singleLine;
  final kind = extractFirstHttpUrl(singleLine) != null ? 'Link' : 'Text';
  if (prefix != null && prefix.isNotEmpty) {
    return '$prefix $kind: ${short.isEmpty ? '(empty)' : short}';
  }
  return '$kind: ${short.isEmpty ? '(empty)' : short}';
}
