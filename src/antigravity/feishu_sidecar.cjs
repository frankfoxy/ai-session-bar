// Runs in the Antigravity desktop host or as a one-shot Session Bar client.
const crypto = require("node:crypto");
const net = require("node:net");
const http = require("node:http");
const fs = require("node:fs");
const path = require("node:path");

const MAX_FRAME = 80_000;
const MAX_TEXT = 12_000;
const HEX_KEY = /^[a-f0-9]{64}$/;
const UUID = /^[a-f0-9]{8}(-[a-f0-9]{4}){3}-[a-f0-9]{12}$/i;
const API = "/exa.language_server_pb.LanguageServerService/";
const MAX_IMAGE = 10 * 1024 * 1024;
const MAX_IMAGE_BATCH = 24 * 1024 * 1024;
const IMAGE_TYPES = { png: "image/png", jpg: "image/jpeg", webp: "image/webp", gif: "image/gif" };

function pipeName(key) {
    const suffix = crypto.createHash("sha256").update(key).digest("hex").slice(0, 32);
    return "\\\\.\\pipe\\codex-session-bar-antigravity-" + suffix;
}

function proof(key, label, ...fields) {
    return crypto.createHmac("sha256", key)
        .update(JSON.stringify([label, ...fields])).digest("hex");
}

function matches(actual, expected) {
    return typeof actual === "string" && HEX_KEY.test(actual)
        && crypto.timingSafeEqual(Buffer.from(actual, "hex"), Buffer.from(expected, "hex"));
}

function readFrame(socket) {
    return new Promise((resolve, reject) => {
        let frame = Buffer.alloc(0);
        function cleanup() {
            socket.off("data", onData);
            socket.off("close", onClose);
        }
        function onClose() {
            cleanup();
            reject(new Error("Connection closed"));
        }
        function onData(chunk) {
            if (frame.length + chunk.length > MAX_FRAME) {
                cleanup();
                socket.destroy();
                reject(new Error("Frame too large"));
                return;
            }
            frame = Buffer.concat([frame, chunk]);
            const end = frame.indexOf(10);
            if (end < 0) return;
            cleanup();
            try {
                if (end + 1 !== frame.length) throw new Error("Unexpected trailing frame");
                resolve(JSON.parse(frame.subarray(0, end).toString("utf8")));
            } catch (error) {
                reject(error);
            }
        }
        socket.on("data", onData);
        socket.once("close", onClose);
    });
}

function writeFrame(socket, data) {
    socket.write(JSON.stringify(data) + "\n");
}

function connectOptions() {
    const configured = process.env.ANTIGRAVITY_LS_ADDRESS || "";
    const token = process.env.ANTIGRAVITY_CSRF_TOKEN || "";
    if (!/^(?:http:\/\/)?(?:127\.0\.0\.1|localhost|\[::1\]):[0-9]{1,5}$/i.test(configured)
        || !/^[\x21-\x7e]{1,512}$/.test(token)) return null;
    const address = new URL(configured.startsWith("http://") ? configured : "http://" + configured);
    return { address, token };
}

async function nativeImages(files) {
    const media = [];
    let totalBytes = 0;
    for (const file of files) {
        const directory = path.dirname(file);
        const name = path.basename(file);
        const match = /^Feishu-image-[1-4]\.(png|jpg|webp|gif)$/.exec(name);
        const normalize = (p) => path.resolve(p).replace(/^\\\\\?\\/, "").toLowerCase();
        if (!match || !path.isAbsolute(file) || !/^feishu-images-[a-f0-9]{16}$/.test(path.basename(directory))
            || normalize(await fs.promises.realpath(file)) !== normalize(file)) {
            throw new Error("Invalid staging file");
        }
        const reader = await fs.promises.open(file, "r");
        try {
            const info = await reader.stat();
            if (!info.isFile() || info.size < 1 || info.size > MAX_IMAGE || totalBytes + info.size > MAX_IMAGE_BATCH) {
                throw new Error("Invalid size");
            }
            const buffer = Buffer.alloc(info.size);
            let offset = 0;
            while (offset < buffer.length) {
                const { bytesRead } = await reader.read(buffer, offset, buffer.length - offset, null);
                if (!bytesRead) throw new Error("Incomplete image");
                offset += bytesRead;
            }
            totalBytes += buffer.length;
            media.push({
                mediaId: crypto.randomUUID(),
                mimeType: IMAGE_TYPES[match[1]],
                description: name,
                displayName: name,
                inlineData: buffer.toString("base64")
            });
        } finally {
            await reader.close();
        }
    }
    return media;
}

function nativeCall(host, method, payload) {
    return new Promise((resolve) => {
        if (!host) { resolve("unavailable"); return; }
        const body = JSON.stringify(payload);
        let written = false;
        const request = http.request(new URL(API + method, host.address), {
            method: "POST",
            agent: false,
            headers: {
                "Content-Type": "application/json",
                "Connect-Protocol-Version": "1",
                "Content-Length": Buffer.byteLength(body),
                "X-Codeium-Csrf-Token": host.token
            }
        }, (response) => {
            let bytes = Buffer.alloc(0);
            response.on("data", (chunk) => {
                if (bytes.length + chunk.length > 16_384) response.destroy();
                else bytes = Buffer.concat([bytes, chunk]);
            });
            response.on("error", () => resolve("unconfirmed"));
            response.on("aborted", () => resolve("unconfirmed"));
            response.on("end", () => {
                if (response.statusCode === 401 || response.statusCode === 403) {
                    resolve("unavailable"); return;
                }
                if (response.statusCode === 413 && payload.media?.length) {
                    resolve("invalid_images"); return;
                }
                let parsed;
                try { parsed = JSON.parse(bytes.toString("utf8")); }
                catch { resolve("unconfirmed"); return; }
                if (response.statusCode === 200 && parsed && typeof parsed === "object"
                    && !Array.isArray(parsed) && !parsed.error && !parsed.code) {
                    resolve("sent");
                } else if (parsed?.code === "not_found") {
                    resolve("missing");
                } else if (parsed?.code === "failed_precondition" || response.statusCode === 409) {
                    resolve("busy");
                } else if (parsed?.code === "invalid_argument" && payload.media?.length) {
                    resolve("invalid_images");
                } else {
                    resolve("unconfirmed");
                }
            });
        });
        const timer = setTimeout(() => request.destroy(), 9000);
        request.once("close", () => clearTimeout(timer));
        request.once("finish", () => { written = true; });
        request.once("error", () => resolve(written ? "unconfirmed" : "unavailable"));
        request.end(body);
    });
}

function isPidAlive(pid) {
    if (!Number.isInteger(pid) || pid <= 1) return false;
    try {
        process.kill(pid, 0);
        return true;
    } catch (error) {
        return error?.code === "EPERM";
    }
}

function supersedeExisting(key) {
    return new Promise((resolve) => {
        const socket = net.createConnection(pipeName(key));
        socket.setTimeout(2_000, () => socket.destroy());
        socket.on("error", () => socket.destroy());
        (async () => {
            try {
                const challenge = crypto.randomBytes(32).toString("hex");
                const greeting = readFrame(socket);
                writeFrame(socket, { challenge });
                const { nonce, proof: hostProof } = await greeting;
                if (typeof nonce !== "string" || !HEX_KEY.test(nonce)
                    || !matches(hostProof, proof(key, "host", challenge, nonce))) {
                    return false;
                }
                const receipt = readFrame(socket);
                writeFrame(socket, { supersede: true, mac: proof(key, "supersede", challenge, nonce) });
                return (await receipt).outcome === "superseded";
            } catch {
                return false;
            } finally {
                socket.destroy();
            }
        })().then(resolve, () => resolve(false));
    });
}

function serve(key) {
    const host = connectOptions();
    if (!host) {
        process.exitCode = 1;
        return;
    }
    const active = new Set();
    let sendingImages = false;
    let shuttingDown = false;
    let parentWatch = null;
    let attempts = 0;
    const pipe = pipeName(key);
    let server;
    function shutdown(code) {
        if (shuttingDown) return;
        shuttingDown = true;
        if (parentWatch) {
            clearInterval(parentWatch);
            parentWatch = null;
        }
        process.exitCode = code;
        try { server?.close(); } catch {}
        setTimeout(() => process.exit(code), 300).unref();
    }
    server = net.createServer(async (socket) => {
        socket.setTimeout(12_000, () => socket.destroy());
        socket.on("error", () => socket.destroy());
        try {
            const { challenge } = await readFrame(socket);
            if (typeof challenge !== "string" || !HEX_KEY.test(challenge)) return;
            const nonce = crypto.randomBytes(32).toString("hex");
            const incoming = readFrame(socket);
            writeFrame(socket, { nonce, proof: proof(key, "host", challenge, nonce),
                imageProof: proof(key, "native_media", challenge, nonce) });
            const { id, text, mac, probe, supersede, images = [] } = await incoming;
            if (supersede === true && matches(mac, proof(key, "supersede", challenge, nonce))) {
                socket.end(JSON.stringify({ outcome: "superseded" }) + "\n");
                shutdown(0);
                return;
            }
            if (probe === true && matches(mac, proof(key, "probe", challenge, nonce))) {
                const result = await nativeCall(host, "GetCascadeTrajectory",
                    { cascadeId: "00000000-0000-0000-0000-000000000000" });
                const outcome = result === "missing" ? "ready" : "unavailable";
                socket.end(JSON.stringify({ outcome }) + "\n");
                if (outcome === "unavailable") shutdown(1);
                return;
            }
            if (typeof id !== "string" || !UUID.test(id) || typeof text !== "string"
                || Buffer.byteLength(text) > MAX_TEXT || !Array.isArray(images)
                || images.length > 4 || !images.every(file => typeof file === "string" && file.length <= 2048)) return;
            const withImages = images.length > 0;
            if (!withImages && !text.trim()) return;
            const signature = withImages
                ? proof(key, "reply_with_images", challenge, nonce, id, text, images)
                : proof(key, "reply", challenge, nonce, id, text);
            if (!matches(mac, signature)) return;
            let outcome = "busy";
            if (!active.has(id) && active.size < 16 && (!withImages || !sendingImages)) {
                active.add(id);
                if (withImages) sendingImages = true;
                try {
                    let media = [];
                    if (withImages) {
                        try { media = await nativeImages(images); }
                        catch { outcome = "invalid_images"; }
                    }
                    if (outcome !== "invalid_images" && !socket.destroyed) {
                        outcome = await nativeCall(host, "SendUserCascadeMessage", {
                            cascadeId: id, items: text.trim() ? [{ text }] : [], cascadeConfig: {},
                            ...(media.length ? { media } : {})
                        });
                    }
                } finally {
                    active.delete(id);
                    if (withImages) sendingImages = false;
                }
            }
            socket.end(JSON.stringify({ outcome }) + "\n");
            if (outcome === "unavailable") shutdown(1);
        } catch {
            socket.destroy();
        } finally {
            if (!socket.writableEnded) socket.end();
        }
    });
    server.maxConnections = 24;
    server.on("listening", () => {
        if (isPidAlive(process.ppid)) {
            const parentPid = process.ppid;
            parentWatch = setInterval(() => {
                if (!isPidAlive(parentPid)) shutdown(0);
            }, 5000);
            parentWatch.unref();
        }
    });
    server.on("error", async (error) => {
        if (!shuttingDown && error && error.code === "EADDRINUSE" && attempts < 20) {
            attempts += 1;
            if (attempts === 1 || attempts % 5 === 0) await supersedeExisting(key);
            if (!shuttingDown) {
                setTimeout(() => {
                    if (!shuttingDown) server.listen(pipe);
                }, 200);
            }
        } else {
            shutdown(1);
        }
    });
    server.listen(pipe);
}

async function deliver({ key, id, text, probe, images = [] }) {
    if (typeof key !== "string" || !HEX_KEY.test(key)) return "unavailable";
    const socket = net.createConnection(pipeName(key));
    socket.setTimeout(14_000, () => socket.destroy());
    socket.on("error", () => socket.destroy());
    let submitted = false;
    try {
        const challenge = crypto.randomBytes(32).toString("hex");
        const greeting = readFrame(socket);
        writeFrame(socket, { challenge });
        const { nonce, proof: hostProof, imageProof } = await greeting;
        if (typeof nonce !== "string" || !HEX_KEY.test(nonce)
            || !matches(hostProof, proof(key, "host", challenge, nonce))) return "unavailable";
        if (images.length && !matches(imageProof, proof(key, "native_media", challenge, nonce))) {
            return "image_bridge_old";
        }
        const receipt = readFrame(socket);
        submitted = true;
        const request = probe === true
            ? { probe: true, mac: proof(key, "probe", challenge, nonce) }
            : images.length
                ? { id, text, images, mac: proof(key, "reply_with_images", challenge, nonce, id, text, images) }
                : { id, text, mac: proof(key, "reply", challenge, nonce, id, text) };
        writeFrame(socket, request);
        return (await receipt).outcome;
    } catch {
        return submitted ? "unconfirmed" : "unavailable";
    } finally {
        socket.destroy();
    }
}

if (process.argv.slice(2).includes("--serve")) {
    const key = process.env.CSB_ANTIGRAVITY_FEISHU_KEY || "";
    if (HEX_KEY.test(key)) serve(key);
} else {
    try {
        const buffer = Buffer.alloc(MAX_FRAME + 1);
        let size = 0;
        while (size < buffer.length) {
            const read = fs.readSync(0, buffer, size, buffer.length - size);
            if (!read) break;
            size += read;
        }
        if (size > MAX_FRAME) throw new Error("Frame too large");
        deliver(JSON.parse(buffer.subarray(0, size).toString("utf8")))
            .then((outcome) => process.stdout.write(outcome + "\n"), () => process.stdout.write("unavailable\n"));
    } catch {
        process.stdout.write("unavailable\n");
    }
}
