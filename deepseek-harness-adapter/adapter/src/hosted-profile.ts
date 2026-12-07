import { mkdirSync, readFileSync, symlinkSync, writeFileSync } from 'node:fs'
import { join, relative } from 'node:path'
import { fileURLToPath } from 'node:url'
import { stringify } from 'yaml'

const protocolBundles = ['dsh-agentarts-a2a', 'dsh-agentarts-agui'].map(directory => ({
    name: `@agentarts/${directory}`,
    path: fileURLToPath(new URL(`../../plugins/${directory}`, import.meta.url)),
}))

export function materializeHostedProfile(dshHome: string): string {
    const profileDir = join(dshHome, 'profiles', 'agentarts')
    mkdirSync(profileDir, { recursive: true })

    // The app profile owns HTTP; the existing ACP profile owns the agent runtime.
    const manifest = {
        name: 'dsh-profile-agentarts', private: true,
        dependencies: Object.fromEntries(protocolBundles.map(({ name, path }) => [name, `link:${relative(profileDir, path).replaceAll('\\', '/')}`])),
        dsh: { profile: { bundles: protocolBundles.map(({ name }) => name) } },
    }
    const host = { id: 'agentarts-host', name: new URL('./hosted-plugin.js', import.meta.url).href }
    const files = {
        'package.json': `${JSON.stringify(manifest, null, 2)}\n`,
        'cordis.yml': '[]\n',
        'cordis.patch.yml': stringify([{ insert: [host] }]),
    }
    for (const [name, contents] of Object.entries(files)) {
        try {
            writeFileSync(join(profileDir, name), contents, { flag: 'wx' })
        } catch (error) {
            if ((error as NodeJS.ErrnoException).code !== 'EEXIST') throw error
        }
    }
    // Refresh the generated host URL in profiles made with the earlier layout.
    const patchPath = join(profileDir, 'cordis.patch.yml')
    const currentPatch = readFileSync(patchPath, 'utf8')
    const legacyHost = new URL('./plugins/host.js', import.meta.url).href
    const updatedPatch = currentPatch.replaceAll(legacyHost, host.name)
    if (updatedPatch !== currentPatch) writeFileSync(patchPath, updatedPatch)

    const installed = JSON.parse(readFileSync(join(profileDir, 'package.json'), 'utf8')) as typeof manifest
    const modules = join(profileDir, 'node_modules', '@agentarts')
    mkdirSync(modules, { recursive: true })
    for (const { name, path } of protocolBundles) {
        if (installed.dependencies?.[name] !== manifest.dependencies[name]) continue
        try {
            // Keep protocol packages and the HTTP host on the same installed SDK instance.
            symlinkSync(path, join(profileDir, 'node_modules', name), process.platform === 'win32' ? 'junction' : 'dir')
        } catch (error) {
            if ((error as NodeJS.ErrnoException).code !== 'EEXIST') throw error
        }
    }
    return profileDir
}
