// Apply only to an isolated checkout of the recorded upstream source. No package installs or builds.
import { readFileSync, realpathSync } from 'node:fs'
import { createHash } from 'node:crypto'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { execFileSync } from 'node:child_process'

const base = dirname(fileURLToPath(import.meta.url))
const [action, arg] = process.argv.slice(2)
if (!['check', 'apply', 'reverse-check', 'reverse'].includes(action) || !arg) {
  throw Error('usage: node prepare.mjs <check|apply|reverse-check|reverse> <isolated Orca source root>')
}
const cwd = realpathSync(arg)
const run = (args, input) => execFileSync('git', args, {cwd, input, encoding:'utf8'})
if (realpathSync(run(['rev-parse','--show-toplevel']).trim()) !== cwd) throw Error('Expected repository root')
const reverse = action.startsWith('reverse')
const index = JSON.parse(readFileSync(join(base,'base-sha256.json'),'utf8'))
if (!reverse) for (const [relative, hash] of Object.entries(index)) {
  const file = join(cwd, relative)
  if (realpathSync(file) !== file || createHash('sha256').update(readFileSync(file)).digest('hex') !== hash) {
    throw Error('Upstream revision or local content differs: ' + relative)
  }
}
let patch = readFileSync(join(base,'orca-1.4.305.patch'),'utf8')
for (const file of [
  'src/shared/ai-vault/contracts/closed-session.ts',
  'src/main/ipc/ai-vault/closed-session-page.ts',
  'src/renderer/src/components/right-sidebar/ai-vault/panel/ClosedSessionPicker.tsx'
]) {
  const lines=readFileSync(join(base,'overlay',file),'utf8').trimEnd().split('\n')
  patch += 'diff --git a/'+file+' b/'+file+'\nnew file mode 100644\n--- /dev/null\n+++ b/'+file+'\n'
  patch += '@@ -0,0 +1,'+lines.length+' @@\n'+lines.map(line=>'+'+line+'\n').join('')
}
const args=['apply','--whitespace=error',...(reverse ? ['--reverse'] : [])]
run([...args,'--check','-'],patch)
if (action === 'apply' || action === 'reverse') run([...args,'-'],patch)
console.log('CHX-106:', action, 'OK')
