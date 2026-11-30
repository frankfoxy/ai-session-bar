const readline = require("node:readline");
const path = require("node:path");

const emit = (value) => process.stdout.write(JSON.stringify(value) + "\n");
const input = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });

function replyContent(type, content) {
    const value = JSON.parse(content);
    if (type === "text") return { text: value?.text, images: [] };
    if (type === "image") return { text: "", images: [value?.image_key] };
    if (type !== "post") return;

    const post = Array.isArray(value?.content) ? value :
        [value?.zh_cn, value?.en_us, ...Object.values(value ?? {})]
            .find((item) => Array.isArray(item?.content));
    if (!post || !post.content.every(Array.isArray)) return;
    const images = [];
    const lines = post.content.map((line) => line.map((part) => {
        if (part?.tag === "img") {
            images.push(part.image_key);
            return "";
        }
        if (part?.tag === "a") return part.text || part.href || "";
        if (part?.tag === "code_block") return part.text || "";
        return ["text", "at", "emotion"].includes(part?.tag) ? part.text || "" : "";
    }).join(""));
    return { text: [post.title || "", ...lines].filter(Boolean).join("\n"), images };
}

input.once("line", (line) => {
    try {
        const lark = require(path.join(process.cwd(), "feishu-sdk", "node_modules", "@larksuiteoapi", "node-sdk"));
        const { appId, appSecret, recipient } = JSON.parse(line);
        const quiet = Object.fromEntries(["trace", "debug", "info", "warn", "error"].map((level) => [level, () => {}]));
        const pending = new Map();
        let sequence = 0;
        input.on("line", (line) => {
            let ack;
            try { ack = JSON.parse(line); } catch { return; }
            pending.get(ack?.request)?.(typeof ack.title === "string" ? ack.title : "");
        });
        const dispatcher = new lark.EventDispatcher({ logger: quiet }).register({
            "card.action.trigger": async ({ app_id, operator, context, action }) => {
                if ((app_id && app_id !== appId) || !recipient || operator?.open_id !== recipient ||
                    action?.value?.session_bar !== "reply") return {};
                const message = context?.open_message_id;
                const zh = action.value.zh === true;
                if (!/^om_[\w-]{1,128}$/.test(message ?? "")) return {};
                const request = ++sequence;
                const title = await new Promise((resolve) => {
                    const finish = (title) => {
                        pending.delete(request);
                        clearTimeout(timer);
                        resolve(title);
                    };
                    const timer = setTimeout(() => finish(""), 2200);
                    pending.set(request, finish);
                    emit({kind:"select_reply", request, sender:operator.open_id, message, until:Date.now() + 1600});
                });
                return {toast: title
                    ? {type:"success", content:zh ? `已选中「${title}」。请在下方发送文字或图片。` : `Selected "${title}". Send text or an image below.`}
                    : {type:"error", content:zh ? "暂时无法选择此会话，请长按通知引用回复。" : "Could not select this chat. Quote the notification to reply."}};
            },
            "im.message.receive_v1": ({ app_id, sender, message }) => {
                if (app_id && app_id !== appId) return;
                if (sender?.sender_type !== "user" || message?.chat_type !== "p2p") return;
                const openId = sender.sender_id?.open_id;
                if (!openId || (recipient && openId !== recipient) || typeof message.content !== "string" || message.content.length > 16000) return;
                let body;
                try { body = replyContent(message.message_type, message.content); } catch { return; }
                if (typeof body?.text !== "string" || body.text.length > 4000 ||
                    !body.images.every((key) => typeof key === "string" && /^img_[\w-]{1,128}$/.test(key))) return;
                if (!recipient && (body.images.length || body.text.trim() !== "/whoami")) return;
                emit({
                    kind: "reply", sender: openId, id: message.message_id,
                    quote: message.parent_id || message.root_id || undefined, at: message.create_time, ...body,
                });
            },
        });
        const client = new lark.WSClient({ appId, appSecret, domain: lark.Domain.Feishu, logger: quiet });
        let previous;
        setInterval(() => {
            const { state } = client.getConnectionStatus();
            if (state !== previous) emit({ kind: "connection", connected: state === "connected" });
            previous = state;
            if (state === "failed") process.exit(1);
        }, 1000).unref();
        Promise.resolve(client.start({ eventDispatcher: dispatcher })).catch(() => process.exit(1));
    } catch {
        process.exit(1);
    }
});
input.once("close", () => process.exit(0));
