/* u-blox NEO-M9N on SPI (RF board, as RFBoard26 neom9n.c reads it): idle 0xFF, one navigation epoch per
 * CFG-RATE-MEAS x CFG-RATE-NAV of virtual time (1 s until configured) with UTC = SIM_UTC_EPOCH_MS (the wall clock at
 * the bay's virtual 0, the epoch the station on the bay's clock uses too) plus the bay's virtual time, so a bay
 * slipping under host load keeps the GPS time on the station's scale (the host clock without it: a GPS that ran
 * ahead became the boards' network time), and a UBX ACK-ACK for every UBX frame written.
 *
 * CFG-VALSET (neom9n_config.c) is honoured for the keys the RF firmware sets, RAM layer: CFG-RATE-MEAS/NAV,
 * CFG-SPIOUTPROT-UBX/NMEA, CFG-MSGOUT-UBX_NAV_PVT_SPI and the NMEA GGA/RMC SPI outputs (the other NMEA outputs are
 * recorded and never emitted, as before). Each epoch emits UBX NAV-PVT when it is enabled on SPI, then GGA and RMC
 * unless their output is 0; a message rate n emits every n-th epoch. With no VALSET the stream is GGA + RMC once a
 * second, exactly as before NAV-PVT existed. An epoch is emitted only once the previous one has been read out, so
 * a host that stops reading keeps one bounded batch and messages are never spliced.
 *
 * Configured by "gps <bus>" in SIM_DEVICES; the position comes from the plant (SIM_MSG_ADC device "gps":
 * "lat,lon,alt_msl,speed_mps,course_deg,fix,sats[,vel_n,vel_e,vel_d[,accel_mps2[,air4g_dropout]]]"); before that
 * the module reports no fix. Without the velocity fields NAV-PVT derives N/E from speed and course and D by differencing the altitude;
 * without the acceleration (kinematic, 0 at rest) it is the change in velocity between plant samples. NAV-PVT
 * carries the plant position moved on by that velocity since the plant's sample (the plant samples every 50 ms,
 * the receiver runs at up to 10 Hz); NMEA reports the plant sample as before. Fault gps_no_fix: fix 0 from the plant.
 *
 * By default the fix is kept at any speed and acceleration: whether the real receiver drops its fix beyond its
 * dynamic model's limits (it may keep a valid, noisier one) is not known, and the firmware uses any fix it reports.
 * Fault gps_air4g_dropout (the plant's air4g_dropout flag) models the pessimistic case: with CFG-NAVSPG-DYNMODEL 8
 * (airborne <4g, as the RF firmware sets it) a plant sample beyond GPS_AIR4G_MAX_ACCEL_MPS2 or
 * GPS_AIR4G_MAX_VSPEED_MPS loses the fix (NAV-PVT and NMEA), and it returns GPS_REACQUIRE_NS after the first sample
 * back within them (or after the fault clears). Without dynamic model 8 the fault has no effect. The receiver's
 * export-control limits (about 500 m/s, very high altitude) are not modelled. */
#include "sim.h"
#include "main.h"
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define GPS_DEG (3.14159265358979323846 / 180.0)
/* Approximate u-blox airborne <4g limits (4 g acceleration, 100 m/s vertical velocity) and a short reacquisition
 * after the dynamics come back within them. Used only under fault gps_air4g_dropout. */
#define GPS_AIR4G_MAX_ACCEL_MPS2 (4.0 * 9.80665)
#define GPS_AIR4G_MAX_VSPEED_MPS 100.0
#define GPS_REACQUIRE_NS         2000000000ull
#define CFG_NAVSPG_DYNMODEL  0x20110021u
#define CFG_RATE_MEAS        0x30210001u
#define CFG_RATE_NAV         0x30210002u
#define CFG_SPIOUTPROT_UBX   0x107a0001u
#define CFG_SPIOUTPROT_NMEA  0x107a0002u
#define CFG_MSGOUT_NAV_PVT   0x2091000au
#define CFG_MSGOUT_GGA       0x209100beu
#define CFG_MSGOUT_RMC       0x209100afu
#define CFG_MSGOUT_GLL       0x209100cdu
#define CFG_MSGOUT_GSA       0x209100c3u
#define CFG_MSGOUT_GSV       0x209100c8u
#define CFG_MSGOUT_VTG       0x209100b4u
#define CFG_MSGOUT_GNS       0x209100b9u

static struct {
    int present; char bus[8];
    double lat, lon, alt, speed, course; int fix, sats;
    double vn, ve, vd;               /* m/s, NED */
    uint64_t set_ns; int have_set;   /* node time of the last plant sample */
    int dyn_lost; uint64_t reacquire_ns; /* beyond the dynamic model's limits / fix back at this node time */
    char out[512]; int out_len, out_pos;
    uint64_t next_ns, epochs;
    uint8_t ubx[6]; int ubx_pos;     /* sync, sync, class, id, len lo, len hi */
    unsigned ubx_left, ubx_len;      /* payload + checksum still to come, payload length */
    uint8_t payload[256];
    /* receiver configuration (M9 defaults; the NMEA outputs this model does not emit default off) */
    struct { uint16_t meas_ms, nav_rate; uint8_t dyn_model, ubx_out, nmea_out, nav_pvt, gga, rmc, gll, gsa, gsv, vtg, gns; } cfg;
} g = { .cfg = { 1000, 1, 0, 1, 1, 0, 1, 1, 0, 0, 0, 0, 0 } };

void sim_gps_set(const char *csv)
{
    double v[12] = {0}; int n = 0; const char *p = csv;
    while (n < 12 && p && *p) { char *end; v[n] = strtod(p, &end); if (end == p) break; n++; p = *end == ',' ? end + 1 : NULL; }
    if (n < 6) return;
    uint64_t now = sim_now_ns();
    double vn0 = g.vn, ve0 = g.ve, vd0 = g.vd;
    if (n >= 10) {
        g.vn = v[7]; g.ve = v[8]; g.vd = v[9];
    } else {
        double c = v[4] * GPS_DEG;
        g.vn = v[3] * cos(c); g.ve = v[3] * sin(c);
        g.vd = g.have_set && now > g.set_ns ? -(v[2] - g.alt) / ((double)(now - g.set_ns) / 1e9) : 0.0;
    }
    g.lat = v[0]; g.lon = v[1]; g.alt = v[2]; g.speed = v[3]; g.course = v[4]; g.fix = v[5] != 0; g.sats = n > 6 ? (int)v[6] : 12;
    double accel = n >= 11 ? v[10]
        : g.have_set && now > g.set_ns ? sqrt((g.vn - vn0) * (g.vn - vn0) + (g.ve - ve0) * (g.ve - ve0) + (g.vd - vd0) * (g.vd - vd0))
              / ((double)(now - g.set_ns) / 1e9) : 0.0;
    g.set_ns = now; g.have_set = 1;
    int dropout = n >= 12 && v[11] != 0;
    if (dropout && g.cfg.dyn_model == 8 && (fabs(accel) > GPS_AIR4G_MAX_ACCEL_MPS2 || fabs(g.vd) > GPS_AIR4G_MAX_VSPEED_MPS)) {
        g.dyn_lost = 1;
    } else if (g.dyn_lost) {
        g.dyn_lost = 0; g.reacquire_ns = now + GPS_REACQUIRE_NS;
    }
}
/* The receiver's fix: the plant's (gps_no_fix clears it) unless the dynamics took it and it is not reacquired. */
static int have_fix(void) { return g.fix && !g.dyn_lost && sim_now_ns() >= g.reacquire_ns; }

/* Whole messages only: a message that does not fit is dropped, never cut. */
static void push(const void *s, int l) { if (g.out_len + l < (int)sizeof g.out) { memcpy(g.out + g.out_len, s, (size_t)l); g.out_len += l; } }
static void nmea(const char *body)
{
    unsigned char cs = 0; for (const char *c = body; *c; c++) cs ^= (unsigned char)*c;
    char line[160]; snprintf(line, sizeof line, "$%s*%02X\r\n", body, cs); push(line, (int)strlen(line));
}
static void coord(char *buf, size_t n, double deg, int lat)
{
    double a = fabs(deg); int d = (int)a; double m = (a - d) * 60.0;
    if (lat) snprintf(buf, n, "%02d%08.5f,%c", d, m, deg < 0 ? 'S' : 'N');
    else snprintf(buf, n, "%03d%08.5f,%c", d, m, deg < 0 ? 'W' : 'E');
}
static void utc_now(struct timespec *ts)
{
    static long long epoch_ms = -1;
    if (epoch_ms < 0) { const char *e = getenv("SIM_UTC_EPOCH_MS"); epoch_ms = e && *e ? atoll(e) : 0; }
    if (epoch_ms > 0) {
        uint64_t utc_ns = (uint64_t)epoch_ms * 1000000ull + sim_local_to_global(sim_now_ns());
        ts->tv_sec = (time_t)(utc_ns / 1000000000ull); ts->tv_nsec = (long)(utc_ns % 1000000000ull);
    } else {
        clock_gettime(CLOCK_REALTIME, ts);
    }
}
static void sentences(const struct timespec *ts, int fix, int gga, int rmc)
{
    time_t secs = ts->tv_sec; struct tm u; gmtime_r(&secs, &u);
    char hms[16], dmy[8], la[24], lo[24], body[140];
    snprintf(hms, sizeof hms, "%02d%02d%02d.%02ld", u.tm_hour, u.tm_min, u.tm_sec, ts->tv_nsec / 10000000L);
    snprintf(dmy, sizeof dmy, "%02d%02d%02d", u.tm_mday, u.tm_mon + 1, u.tm_year % 100);
    if (fix) {
        coord(la, sizeof la, g.lat, 1); coord(lo, sizeof lo, g.lon, 0);
        if (gga) { snprintf(body, sizeof body, "GPGGA,%s,%s,%s,1,%02d,0.8,%.1f,M,-25.0,M,,", hms, la, lo, g.sats, g.alt); nmea(body); }
        if (rmc) { snprintf(body, sizeof body, "GPRMC,%s,A,%s,%s,%.2f,%.1f,%s,,,A", hms, la, lo, g.speed * 1.943844, g.course, dmy); nmea(body); }
    } else {
        if (gga) { snprintf(body, sizeof body, "GPGGA,%s,,,,,0,00,99.99,,,,,,", hms); nmea(body); }
        if (rmc) { snprintf(body, sizeof body, "GPRMC,%s,V,,,,,,,%s,,,N", hms, dmy); nmea(body); }
    }
}
static void ubx_frame(uint8_t cls, uint8_t id, const uint8_t *p, uint16_t len)
{
    uint8_t f[8 + 92];
    if (len > sizeof f - 8) return;
    f[0] = 0xB5; f[1] = 0x62; f[2] = cls; f[3] = id; f[4] = (uint8_t)len; f[5] = (uint8_t)(len >> 8);
    if (len) memcpy(f + 6, p, len);
    uint8_t a = 0, b = 0; for (int i = 2; i < 6 + len; i++) { a = (uint8_t)(a + f[i]); b = (uint8_t)(b + a); }
    f[6 + len] = a; f[7 + len] = b;
    push(f, 8 + len);
}
static void put_u16(uint8_t *p, uint32_t v) { p[0] = (uint8_t)v; p[1] = (uint8_t)(v >> 8); }
static void put_u32(uint8_t *p, uint32_t v) { for (int i = 0; i < 4; i++) p[i] = (uint8_t)(v >> (8 * i)); }
static int32_t scaled(double v, double k) { double s = round(v * k); return s > 2147483647.0 ? 2147483647 : s < -2147483648.0 ? INT32_MIN : (int32_t)s; }
static void nav_pvt(const struct timespec *ts, int fix)
{
    uint8_t p[92] = {0};
    time_t secs = ts->tv_sec; struct tm u; gmtime_r(&secs, &u);
    /* GPS time of week: GPS time runs 18 leap seconds ahead of UTC from 1980-01-06 */
    long long gps_ms = ((long long)ts->tv_sec - 315964800LL + 18) * 1000LL + ts->tv_nsec / 1000000L;
    put_u32(p + 0, (uint32_t)(((gps_ms % 604800000LL) + 604800000LL) % 604800000LL));
    put_u16(p + 4, (uint32_t)(u.tm_year + 1900)); p[6] = (uint8_t)(u.tm_mon + 1); p[7] = (uint8_t)u.tm_mday;
    p[8] = (uint8_t)u.tm_hour; p[9] = (uint8_t)u.tm_min; p[10] = (uint8_t)u.tm_sec;
    p[11] = 0x07;                                     /* validDate, validTime, fullyResolved */
    put_u32(p + 12, fix ? 20u : 1000000u);          /* tAcc ns */
    put_u32(p + 16, (uint32_t)ts->tv_nsec);           /* nano */
    p[22] = 0xE0;                                     /* confirmedAvai, confirmedDate, confirmedTime */
    if (fix) {
        uint64_t now = sim_now_ns();
        double dt = g.have_set && now > g.set_ns ? (double)(now - g.set_ns) / 1e9 : 0.0;
        if (dt > 2.0) dt = 2.0;                       /* a stale plant sample is held, not flown on */
        double lat = g.lat + g.vn * dt / 111320.0;
        double lon = g.lon + g.ve * dt / (111320.0 * cos(g.lat * GPS_DEG));
        double msl = g.alt - g.vd * dt;
        double gs = hypot(g.vn, g.ve), head = atan2(g.ve, g.vn) / GPS_DEG;
        if (head < 0.0) head += 360.0;
        p[20] = 3; p[21] = 0x01;                      /* 3D fix, gnssFixOK */
        p[23] = (uint8_t)(g.sats < 0 ? 0 : g.sats > 255 ? 255 : g.sats);
        put_u32(p + 24, (uint32_t)scaled(lon, 1e7)); put_u32(p + 28, (uint32_t)scaled(lat, 1e7));
        put_u32(p + 32, (uint32_t)scaled(msl, 1e3)); put_u32(p + 36, (uint32_t)scaled(msl, 1e3));  /* ellipsoid = MSL */
        put_u32(p + 40, 2500); put_u32(p + 44, 4000);
        put_u32(p + 48, (uint32_t)scaled(g.vn, 1e3)); put_u32(p + 52, (uint32_t)scaled(g.ve, 1e3));
        put_u32(p + 56, (uint32_t)scaled(g.vd, 1e3)); put_u32(p + 60, (uint32_t)scaled(gs, 1e3));
        put_u32(p + 64, (uint32_t)scaled(head, 1e5)); put_u32(p + 68, 300); put_u32(p + 72, 50000);  /* headAcc 0.5 deg */
        put_u16(p + 76, 120);                         /* pDOP 1.2 */
    } else {
        put_u32(p + 40, 0xFFFFFFFFu); put_u32(p + 44, 0xFFFFFFFFu); put_u32(p + 68, 20000); put_u32(p + 72, 18000000);
        put_u16(p + 76, 9999); p[78] = 0x01;          /* invalidLlh */
    }
    ubx_frame(0x01, 0x07, p, sizeof p);
}
static int due(uint8_t rate) { return rate && g.epochs % rate == 0; }
static void epoch(void)
{
    struct timespec ts; utc_now(&ts);
    int fix = have_fix();
    if (g.cfg.ubx_out && due(g.cfg.nav_pvt)) nav_pvt(&ts, fix);
    if (g.cfg.nmea_out) sentences(&ts, fix, due(g.cfg.gga), due(g.cfg.rmc));
    g.epochs++;
}
static uint64_t epoch_ns(void) { return (uint64_t)g.cfg.meas_ms * g.cfg.nav_rate * 1000000ull; }

static void apply(uint32_t key, uint64_t v)
{
    switch (key) {
    case CFG_NAVSPG_DYNMODEL: g.cfg.dyn_model = (uint8_t)v; break;
    case CFG_RATE_MEAS: if (v >= 25 && v <= 65535) g.cfg.meas_ms = (uint16_t)v; break;
    case CFG_RATE_NAV: if (v >= 1 && v <= 128) g.cfg.nav_rate = (uint16_t)v; break;
    case CFG_SPIOUTPROT_UBX: g.cfg.ubx_out = v != 0; break;
    case CFG_SPIOUTPROT_NMEA: g.cfg.nmea_out = v != 0; break;
    case CFG_MSGOUT_NAV_PVT: g.cfg.nav_pvt = (uint8_t)v; break;
    case CFG_MSGOUT_GGA: g.cfg.gga = (uint8_t)v; break;
    case CFG_MSGOUT_RMC: g.cfg.rmc = (uint8_t)v; break;
    case CFG_MSGOUT_GLL: g.cfg.gll = (uint8_t)v; break;
    case CFG_MSGOUT_GSA: g.cfg.gsa = (uint8_t)v; break;
    case CFG_MSGOUT_GSV: g.cfg.gsv = (uint8_t)v; break;
    case CFG_MSGOUT_VTG: g.cfg.vtg = (uint8_t)v; break;
    case CFG_MSGOUT_GNS: g.cfg.gns = (uint8_t)v; break;
    default: break;
    }
}
/* CFG-VALSET: version, layers, 2 reserved, then key (U4) / value pairs, the value size from key bits 28-30. Only a
 * write to the RAM layer changes the running configuration. */
static void valset(const uint8_t *p, unsigned len)
{
    if (len < 4 || !(p[1] & 0x01)) return;
    unsigned i = 4;
    while (i + 4 <= len) {
        uint32_t key = (uint32_t)p[i] | (uint32_t)p[i + 1] << 8 | (uint32_t)p[i + 2] << 16 | (uint32_t)p[i + 3] << 24;
        static const unsigned size[8] = {0, 1, 1, 2, 4, 8, 0, 0};
        unsigned n = size[(key >> 28) & 7];
        i += 4;
        if (!n || i + n > len) return;
        uint64_t v = 0; for (unsigned k = 0; k < n; k++) v |= (uint64_t)p[i + k] << (8 * k);
        i += n;
        apply(key, v);
    }
}
static void ubx_done(uint8_t ck_a, uint8_t ck_b)
{
    uint8_t a = 0, b = 0;
    for (int i = 2; i < 6; i++) { a = (uint8_t)(a + g.ubx[i]); b = (uint8_t)(b + a); }
    for (unsigned i = 0; i < g.ubx_len && i < sizeof g.payload; i++) { a = (uint8_t)(a + g.payload[i]); b = (uint8_t)(b + a); }
    if (g.ubx_len <= sizeof g.payload && a == ck_a && b == ck_b && g.ubx[2] == 0x06 && g.ubx[3] == 0x8A)
        valset(g.payload, g.ubx_len);
    uint8_t ack[2] = {g.ubx[2], g.ubx[3]};
    ubx_frame(0x05, 0x01, ack, 2);
}
static void mosi(uint8_t v)
{
    if (g.ubx_left) {
        static uint8_t ck_a;
        unsigned at = g.ubx_len + 2 - g.ubx_left;     /* index within payload + checksum */
        if (at < g.ubx_len) { if (at < sizeof g.payload) g.payload[at] = v; }
        else if (at == g.ubx_len) ck_a = v;
        if (--g.ubx_left == 0) ubx_done(ck_a, v);
        return;
    }
    if (g.ubx_pos == 0 && v != 0xB5) return;
    if (g.ubx_pos == 1 && v != 0x62) { g.ubx_pos = 0; return; }
    g.ubx[g.ubx_pos++] = v;
    if (g.ubx_pos == 6) { g.ubx_len = (unsigned)(g.ubx[4] | (g.ubx[5] << 8)); g.ubx_left = g.ubx_len + 2u; g.ubx_pos = 0; }
}
int sim_gps_xfer(const char *bus, const uint8_t *tx, uint8_t *rx, uint16_t n)
{
    if (!g.present || strcmp(bus, g.bus)) return 0;
    uint64_t now = sim_now_ns();
    if (g.out_pos >= g.out_len) { g.out_pos = g.out_len = 0; }
    if (now >= g.next_ns && g.out_len == 0) { epoch(); g.next_ns = now + epoch_ns(); }
    for (uint16_t i = 0; i < n; i++) {
        mosi(tx ? tx[i] : 0xFF);
        uint8_t r = 0xFF;
        if (g.out_pos < g.out_len) r = (uint8_t)g.out[g.out_pos++];
        if (rx) rx[i] = r;
    }
    return 1;
}
__attribute__((constructor(201))) static void gps_load(void)
{
    const char *path = getenv("SIM_DEVICES");
    FILE *fp = path ? fopen(path, "r") : NULL;
    if (!fp) return;
    char line[256], kind[32], bus[16];
    while (fgets(line, sizeof line, fp))
        if (sscanf(line, "%31s %15s", kind, bus) == 2 && !strcmp(kind, "gps")) { g.present = 1; snprintf(g.bus, sizeof g.bus, "%s", bus); }
    fclose(fp);
}
