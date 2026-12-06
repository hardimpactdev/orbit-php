// Test support only. Runs inside the nested Gateway, never installed in a release (swamp/proof/runner/fleet.py `vault_account`).
// Case input: registers the Vault fixture's disposable account on the planted Vaultwarden, through its Route, with its organization,
// collection and API key, and writes the credentials to a new private file. Usage: node vault-seed.mjs <origin> <output>.
// Adapted from apps/gateway-rust/swamp/vault/fixture/seed.mjs. It prints no credential.
import {
    constants, createCipheriv, createHmac, generateKeyPairSync,
    pbkdf2Sync, publicEncrypt, randomBytes, randomUUID,
} from 'node:crypto';
import { writeFile } from 'node:fs/promises';

const seedOrigin = new URL(process.argv[2]).origin;
const output = process.argv[3];
const email = 'vault-proof@example.test';
const organization = 'Vault proof organization';
const collection = 'Vault proof collection';
const otherCollection = 'Proof other collection';

function encrypt(plaintext, key) {
    const iv = randomBytes(16);
    const cipher = createCipheriv('aes-256-cbc', key.subarray(0, 32), iv);
    const data = Buffer.concat([cipher.update(plaintext), cipher.final()]);
    const mac = createHmac('sha256', key.subarray(32)).update(iv).update(data).digest();
    return '2.' + [iv, data, mac].map(value => value.toString('base64')).join('|');
}

async function post(path, data, token) {
    const form = data instanceof URLSearchParams;
    const headers = {
        accept: 'application/json',
        'content-type': form ? 'application/x-www-form-urlencoded' : 'application/json',
        'bitwarden-client-version': '2026.6.0',
    };
    if (token) headers.authorization = 'Bearer ' + token;
    const response = await fetch(seedOrigin + path, {
        method: 'POST',
        redirect: 'error',
        signal: AbortSignal.timeout(10_000),
        headers,
        body: form ? data : JSON.stringify(data),
    });
    if (!response.ok) throw new Error(`Fixture request ${path} returned HTTP ${response.status}`);
    const value = await response.text();
    return value ? JSON.parse(value) : undefined;
}

async function seed() {
    if (!output) throw new Error('A private output path is required');
    const master_password = randomBytes(32).toString('base64url');
    const kdfIterations = 600_000;
    const masterKey = pbkdf2Sync(master_password, email, kdfIterations, 32, 'sha256');
    const masterPasswordHash = pbkdf2Sync(masterKey, master_password, 1, 32, 'sha256').toString('base64');
    // Bitwarden stretches the PBKDF2 output with HKDF expand, using the output as the PRK.
    const stretch = purpose => createHmac('sha256', masterKey).update(purpose).update(Buffer.from([1])).digest();
    const stretchedKey = Buffer.concat([stretch('enc'), stretch('mac')]);
    const userKey = randomBytes(64);
    const { publicKey, privateKey } = generateKeyPairSync('rsa', { modulusLength: 2048 });
    const emailVerificationToken = await post('/identity/accounts/register/send-verification-email', { email });
    if (typeof emailVerificationToken !== 'string') throw new Error('Fixture registration token is missing');
    await post('/identity/accounts/register/finish', {
        email,
        emailVerificationToken,
        kdf: 0,
        kdfIterations,
        masterPasswordHash,
        key: encrypt(userKey, stretchedKey),
        keys: {
            encryptedPrivateKey: encrypt(privateKey.export({ type: 'pkcs8', format: 'der' }), userKey),
            publicKey: publicKey.export({ type: 'spki', format: 'der' }).toString('base64'),
        },
    });
    const { access_token: token } = await post('/identity/connect/token', new URLSearchParams({
        grant_type: 'password',
        username: email,
        password: masterPasswordHash,
        scope: 'api offline_access',
        client_id: 'cli',
        deviceIdentifier: randomUUID(),
        deviceType: '8',
        deviceName: 'vault-proof-seed',
    }));
    if (!token) throw new Error('Fixture login did not return an access token');
    const organizationKey = randomBytes(64);
    const encryptedOrganizationKey = publicEncrypt({
        key: publicKey, padding: constants.RSA_PKCS1_OAEP_PADDING, oaepHash: 'sha1',
    }, organizationKey);
    const made = await post('/api/organizations', {
        billingEmail: email,
        name: organization,
        collectionName: encrypt(collection, organizationKey),
        key: '4.' + encryptedOrganizationKey.toString('base64'),
        planType: 0,
    }, token);
    if (typeof made?.id !== 'string') throw new Error('Fixture organization has no ID');
    // A second collection of the same organization, where the cases share or copy items: someone else's collection.
    await post(`/api/organizations/${made.id}/collections`, {
        name: encrypt(otherCollection, organizationKey), groups: [], users: [],
    }, token);
    const apiKey = await post('/api/accounts/api-key', { masterPasswordHash }, token);
    const claims = JSON.parse(Buffer.from(token.split('.')[1], 'base64url'));
    if (typeof claims.sub !== 'string' || typeof apiKey?.apiKey !== 'string') {
        throw new Error('Fixture account is missing its API identity');
    }
    await writeFile(output, JSON.stringify({
        url: seedOrigin, email, organization, collection, master_password,
        client_id: 'user.' + claims.sub,
        client_secret: apiKey.apiKey,
    }), { mode: 0o600, flag: 'wx' });
}

try {
    await seed();
} catch (error) {
    // Network and parsing errors can contain protected response data.
    console.error(error.message.startsWith('Fixture ') ? error.message : 'Vault fixture seed failed');
    process.exitCode = 1;
}
