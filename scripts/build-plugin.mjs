import { mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { guides } from '../src/guides.mjs';

const root = fileURLToPath(new URL('../', import.meta.url));
const target = join(root, 'plugin');
const metadata = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8'));
const write = (path, text) => { mkdirSync(dirname(path), { recursive: true }); writeFileSync(path, text, 'utf8'); };

rmSync(target, { recursive: true, force: true });

write(join(target, 'plugin.json'), JSON.stringify({
  $schema: 'https://antigravity.google/schemas/v1/plugin.json',
  name: 'agy-computer-use',
  displayName: 'Windows Computer Use',
  version: metadata.version,
  description: 'Codex-style Windows UIA3 + Local Windows OCR desktop and signed-in Chrome computer use with Set-of-Marks, 180Hz smooth visual indicators, action diffs and QuickJS workflows.',
  logo: 'assets/logo.svg',
  suggestedPrompts: [
    'Mở Calculator trên Windows, tính 125 * 48 và kiểm tra kết quả hiển thị',
    'Mở tab mới trong Chrome đang chạy, lướt trang và tóm tắt nội dung chính',
    'Kiểm tra các cửa sổ đang mở trên màn hình và chụp Set-of-Marks cửa sổ cần thao tác'
  ]
}, null, 2) + '\n');

write(join(target, 'mcp_config.json'), JSON.stringify({
  mcpServers: {
    'agy-computer-use': {
      command: 'node',
      args: [join(root, 'src', 'server.mjs')],
      tools: {
        desktop_windows: { eager: true },
        browser_session: { eager: true }
      }
    }
  }
}, null, 2) + '\n');

write(join(target, 'assets', 'logo.svg'), readFileSync(join(root, '.agent', 'assets', 'logo.svg'), 'utf8'));
write(join(target, 'rules', 'AGENTS.md'), readFileSync(join(root, '.agent', 'rules', 'AGENTS.md'), 'utf8'));
write(join(target, 'agents', 'computer-operator.md'), readFileSync(join(root, '.agent', 'agents', 'computer-operator.md'), 'utf8'));
write(join(target, 'skills', 'agy-computer-use', 'SKILL.md'), readFileSync(join(root, '.agent', 'skills', 'agy-computer-use', 'SKILL.md'), 'utf8'));
for (const [topic, instructions] of Object.entries(guides)) write(join(target, 'skills', 'agy-computer-use', 'references', topic + '.md'), instructions + '\n');
write(join(target, 'README.md'), 'AGY Computer Use for Windows\n\nThis local plugin uses the built runtime at ' + root + '. Keep that project directory in place. After moving it, rebuild and reinstall the plugin. No desktop recordings or evidence files are produced.\n');
process.stdout.write('Built local Antigravity plugin at ' + target + '\n');
