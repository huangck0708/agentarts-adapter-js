import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { expect, it } from 'vitest'
import { parse, stringify } from 'yaml'
import { materializeHostedProfile } from '../src/hosted-profile.js'

it('installs independent DSH bundles and preserves profile edits', () => {
    const home = mkdtempSync(join(tmpdir(), 'agentarts-hosted-profile-'))
    try {
        const profile = materializeHostedProfile(home)
        expect(profile).toBe(join(home, 'profiles', 'agentarts'))
        const manifest = JSON.parse(readFileSync(join(profile, 'package.json'), 'utf8'))
        const bundles = ['@agentarts/dsh-agentarts-a2a', '@agentarts/dsh-agentarts-agui']
        expect(manifest.dsh.profile.bundles).toEqual(bundles)
        for (const name of bundles) {
            const descriptor = JSON.parse(readFileSync(join(profile, 'node_modules', name, 'package.json'), 'utf8'))
            expect(descriptor.name).toBe(name)
            expect(descriptor.dsh.bundle.patch).toBe('./cordis.patch.yml')
        }

        const patch = join(profile, 'cordis.patch.yml')
        const [layer] = parse(readFileSync(patch, 'utf8'))
        expect(layer.insert).toEqual([
            { id: 'agentarts-host', name: expect.stringMatching(/^file:.*\/hosted-plugin\.js$/) },
        ])

        const override = stringify([layer, { id: 'dsh-agentarts-a2a', disabled: true }])
        writeFileSync(patch, override)
        materializeHostedProfile(home)
        expect(readFileSync(patch, 'utf8')).toBe(override)

        writeFileSync(patch, override.replace('hosted-plugin.js', 'plugins/host.js'))
        materializeHostedProfile(home)
        expect(readFileSync(patch, 'utf8')).toBe(override)
    } finally {
        rmSync(home, { recursive: true, force: true })
    }
})
