// corona-handoff: Hyprland's side of corona-login's screen handoff.
//
// At login the plugin shows corona-login's frame (the greeter's wallpaper)
// above Hyprland's own background until the shell's wallpaper layer maps, so
// the greeter fades into the desktop with no black frame, and tells the
// manager with R once it draws. At exit it asks for a frame (P), shows it over
// everything, says E and keeps Hyprland alive until the next greeter shows (D).
//
// Without UMBRIEL_HANDOFF_SOCKET, as in a session not started by corona-login,
// the plugin does nothing.

#include <hyprland/src/desktop/view/LayerSurface.hpp>
#include <hyprland/src/event/EventBus.hpp>
#include <hyprland/src/output/Monitor.hpp>
#include <hyprland/src/plugins/PluginAPI.hpp>
#include <hyprland/src/render/Renderer.hpp>
#include <hyprland/src/render/pass/TexPassElement.hpp>
#include <hyprland/src/state/MonitorState.hpp>
#include <hyprland/src/Compositor.hpp>

#include <chrono>
#include <cstring>
#include <drm_fourcc.h>
#include <fcntl.h>
#include <poll.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

namespace {
    using Clock = std::chrono::steady_clock;

    // What the shell's wallpaper gets to map before we give up waiting for it.
    constexpr auto   kCoverTimeout = std::chrono::seconds(5);
    constexpr size_t kMaxFrame     = 128u << 20;
    constexpr int    kMaxSide      = 16384;
    // Umbriel waits as long for the next greeter.
    constexpr int kDoneTimeoutMs = 40000;

    struct SImage {
        int            width  = 0;
        int            height = 0;
        const uint8_t* pixels = nullptr;
    };

    int                                                     g_socket = -1;
    const uint8_t*                                          g_data   = nullptr;
    size_t                                                  g_size   = 0;
    std::unordered_map<std::string, SP<Render::ITexture>>   g_textures;
    std::unordered_set<std::string>                         g_shown;
    std::unordered_set<std::string>                         g_covered;
    Clock::time_point                                       g_start;
    bool                                                    g_ready   = false;
    bool                                                    g_exiting = false;
    CHyprSignalListener                                     g_render;

    void log(const std::string& text) {
        std::fprintf(stderr, "corona-handoff: %s\n", text.c_str());
    }

    // The record for `connector`, else the unnamed fallback. Records are a
    // 64-byte name, u32 width and height, then XRGB8888 pixels.
    SImage find(const std::string& connector) {
        SImage         selected, fallback;
        const uint8_t* at   = g_data;
        size_t         left = g_size;
        while (left > 0) {
            char     name[64];
            uint32_t size[2];
            if (left < sizeof(name) + sizeof(size))
                return {};
            std::memcpy(name, at, sizeof(name));
            std::memcpy(size, at + sizeof(name), sizeof(size));
            at += sizeof(name) + sizeof(size);
            left -= sizeof(name) + sizeof(size);
            if (name[63] || !size[0] || !size[1] || size[0] > kMaxSide || size[1] > kMaxSide)
                return {};
            const size_t bytes = size_t{size[0]} * size[1] * 4;
            if (bytes > left)
                return {};
            const SImage image{int(size[0]), int(size[1]), at};
            if (connector == name)
                selected = image;
            else if (!name[0])
                fallback = image;
            at += bytes;
            left -= bytes;
        }
        return selected.pixels ? selected : fallback;
    }

    bool connectManager() {
        const char* path = std::getenv("UMBRIEL_HANDOFF_SOCKET");
        if (!path || std::strlen(path) >= sizeof(sockaddr_un::sun_path))
            return false;
        g_socket = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0);
        sockaddr_un address{.sun_family = AF_UNIX};
        std::strcpy(address.sun_path, path);
        ucred     peer{};
        socklen_t len = sizeof(peer);
        if (g_socket < 0 || connect(g_socket, reinterpret_cast<sockaddr*>(&address), sizeof(address)) != 0 ||
            getsockopt(g_socket, SOL_SOCKET, SO_PEERCRED, &peer, &len) != 0 || peer.uid != 0) {
            log("no login manager to hand over with");
            if (g_socket >= 0)
                close(g_socket);
            g_socket = -1;
            return false;
        }
        return true;
    }

    bool readable(int timeoutMs) {
        pollfd event{g_socket, POLLIN, 0};
        return poll(&event, 1, timeoutMs) == 1;
    }

    // F, with a sealed memfd of records when the manager could make one.
    bool receiveFrame(int timeoutMs) {
        if (!readable(timeoutMs))
            return false;
        char tag = 0;
        iovec data{&tag, 1};
        alignas(cmsghdr) char control[CMSG_SPACE(sizeof(int))]{};
        msghdr packet{.msg_iov = &data, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof(control)};
        if (recvmsg(g_socket, &packet, MSG_CMSG_CLOEXEC) != 1 || tag != 'F' || (packet.msg_flags & (MSG_TRUNC | MSG_CTRUNC)))
            return false;
        auto* header = CMSG_FIRSTHDR(&packet);
        if (!header || header->cmsg_type != SCM_RIGHTS)
            return true; // a frame without a picture: Hyprland's background shows
        int fd = -1;
        std::memcpy(&fd, CMSG_DATA(header), sizeof(fd));
        struct stat info{};
        const int   seals    = fcntl(fd, F_GET_SEALS);
        const int   required = F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE;
        if (seals < 0 || (seals & required) != required || fstat(fd, &info) != 0 || info.st_size <= 0 || size_t(info.st_size) > kMaxFrame) {
            close(fd);
            return true;
        }
        void* map = mmap(nullptr, info.st_size, PROT_READ, MAP_PRIVATE, fd, 0);
        close(fd);
        if (map == MAP_FAILED)
            return true;
        if (g_data)
            munmap(const_cast<uint8_t*>(g_data), g_size);
        g_data = static_cast<const uint8_t*>(map);
        g_size = info.st_size;
        g_textures.clear();
        return true;
    }

    void sendTag(char tag) {
        if (g_socket >= 0 && send(g_socket, &tag, 1, MSG_NOSIGNAL) != 1)
            log(std::string("could not send ") + tag);
    }

    SP<Render::ITexture> texture(const PHLMONITOR& monitor) {
        if (auto it = g_textures.find(monitor->m_name); it != g_textures.end())
            return it->second;
        const auto image = find(monitor->m_name);
        SP<Render::ITexture> tex;
        if (image.pixels)
            tex = g_pHyprRenderer->createTexture(DRM_FORMAT_XRGB8888, const_cast<uint8_t*>(image.pixels), image.width * 4, {double(image.width), double(image.height)}, false, true);
        g_textures[monitor->m_name] = tex;
        return tex;
    }

    // The frame over the whole monitor, cropped to cover it like a wallpaper.
    void draw(Render::CRenderContext& ctx, const PHLMONITOR& monitor) {
        const auto tex = texture(monitor);
        if (!tex)
            return;
        const auto   mon   = monitor->m_transformedSize;
        const double scale = std::max(mon.x / tex->m_size.x, mon.y / tex->m_size.y);
        const auto   size  = tex->m_size * scale;
        CTexPassElement::SRenderData data;
        data.box = {(mon - size) / 2.0, size};
        data.tex = tex;
        Render::IHyprRenderer::addPassElement(ctx, makeUnique<CTexPassElement>(std::move(data)));
    }

    bool hasWallpaper(const PHLMONITOR& monitor) {
        for (const auto& layer : monitor->m_layerSurfaceLayers[0]) {
            if (const auto ls = layer.lock(); ls && ls->mapped())
                return true;
        }
        return false;
    }

    bool covering() {
        return g_data && !g_exiting && Clock::now() - g_start < kCoverTimeout;
    }

    void onRender(const Event::SRenderStageEvent& event) {
        const auto& monitor = event.monitor;
        if (!monitor || !event.context)
            return;
        auto& ctx = event.context->get();
        if (event.stage == RENDER_POST_WALLPAPER && covering() && !g_covered.contains(monitor->m_name)) {
            if (hasWallpaper(monitor))
                g_covered.insert(monitor->m_name);
            else {
                draw(ctx, monitor);
                g_shown.insert(monitor->m_name);
            }
        } else if (event.stage == RENDER_LAST_MOMENT && g_exiting)
            draw(ctx, monitor);
    }

    // After each render: R once every monitor showed the frame, and more
    // frames while one still waits for its wallpaper.
    void onRendered(const Event::SRenderStageEvent& event) {
        if (event.stage != RENDER_POST || g_exiting)
            return;
        bool all = true, waiting = false;
        for (const auto& monitor : State::monitorState()->monitors()) {
            if (!monitor->m_enabled)
                continue;
            const bool covered = g_covered.contains(monitor->m_name);
            all                = all && (covered || g_shown.contains(monitor->m_name));
            waiting            = waiting || !covered;
        }
        if (all && !g_ready) {
            g_ready = true;
            sendTag('R');
        }
        if (waiting && covering() && event.monitor)
            g_pHyprRenderer->damageMonitor(event.monitor);
        else if (!covering() && !g_textures.empty())
            g_textures.clear();
    }
} // namespace

APICALL EXPORT std::string PLUGIN_API_VERSION() {
    return HYPRLAND_API_VERSION;
}

APICALL EXPORT PLUGIN_DESCRIPTION_INFO PLUGIN_INIT(HANDLE) {
    const PLUGIN_DESCRIPTION_INFO info{"corona-handoff", "corona-login's screen handoff", "Corona", "0.1"};
    if (!connectManager())
        return info;
    // the manager sends the frame right after it accepted us
    if (!receiveFrame(3000))
        log("no frame from the login manager");
    g_start  = Clock::now();
    g_render = Event::bus()->m_events.render.stage.listen([](const Event::SRenderStageEvent& event) {
        onRender(event);
        onRendered(event);
    });
    return info;
}

// Prototype: runs in Hyprland's cleanup, while monitors and clients still live.
APICALL EXPORT void PLUGIN_EXIT() {
    if (g_socket < 0)
        return;
    sendTag('P');
    if (receiveFrame(3000)) {
        g_exiting = true;
        for (const auto& monitor : State::monitorState()->monitors()) {
            if (monitor->m_enabled)
                g_pHyprRenderer->renderMonitor(monitor);
        }
        sendTag('E');
        // keep seat and page flips going until the next greeter shows
        const auto end = Clock::now() + std::chrono::milliseconds(kDoneTimeoutMs);
        while (Clock::now() < end) {
            if (readable(0)) {
                char tag = 0;
                if (recv(g_socket, &tag, 1, MSG_DONTWAIT) != 1 || tag == 'D')
                    break;
            }
            wl_event_loop_dispatch(g_pCompositor->m_wlEventLoop, 10);
        }
    }
    g_render.reset();
    g_textures.clear();
    close(g_socket);
    g_socket = -1;
}
