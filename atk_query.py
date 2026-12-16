# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 ATK-Pulse Contributors
"""Whitelist-driven multi-protocol HID queries. Host receipt time is not device measurement time."""
from __future__ import annotations

import ctypes
import hashlib
import logging
import time
from contextlib import contextmanager
from datetime import datetime

from data_store import BINDINGS_PATH, has_legacy_f1_v1_history
from protocols import (
    CHARGING_STATE_UNKNOWN,
    BindingStore,
    DeviceRegistry,
    HidTransport,
    get_codec,
    make_device_uid,
    resolve_binding,
)

log = logging.getLogger(__name__)
VID, PID = 0x373B, 0x11D9

_DEFAULT_REGISTRY = DeviceRegistry.load()
MODEL = _DEFAULT_REGISTRY.get_model("atk_f1_v2_ultimate")

ECOSYSTEM_VIDS = frozenset({0x373B, 0x3554, 0x391D})
ECOSYSTEM_KEYWORDS = ("atk", "vxe", "vgn", "dragonfly", "blazing")


def find_unregistered_ecosystem_vid_pids(all_devices: list[dict], registry: DeviceRegistry) -> list[str]:
    """Pure in-memory scan for ATK/VXE/VGN ecosystem devices missing from whitelist."""
    found: set[str] = set()
    for d in all_devices or ():
        vid = d.get("vendor_id")
        pid = d.get("product_id")
        if vid is None or pid is None:
            continue
        vid_i, pid_i = int(vid), int(pid)
        vid_pid = f"{vid_i:04X}:{pid_i:04X}"
        if vid_pid in registry.pending_devices or registry.is_excluded(vid_i, pid_i) or registry.get_receivers(vid_i, pid_i):
            continue
        prod = str(d.get("product_string") or "").lower()
        mfg = str(d.get("manufacturer_string") or "").lower()
        text = f"{prod} {mfg}"
        if vid_i in ECOSYSTEM_VIDS or any(kw in text for kw in ECOSYSTEM_KEYWORDS):
            found.add(vid_pid)
    return sorted(found)


@contextmanager
def device_guard(mutex_name: str = "Local\\ATK_Battery_373B_11D9_query"):
    """Cooperative per-device lock; older apps and vendor hubs do not participate."""
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CreateMutexW.argtypes = (ctypes.c_void_p, ctypes.c_int, ctypes.c_wchar_p)
    kernel.CreateMutexW.restype = ctypes.c_void_p
    kernel.WaitForSingleObject.argtypes = (ctypes.c_void_p, ctypes.c_uint)
    kernel.ReleaseMutex.argtypes = (ctypes.c_void_p,)
    kernel.CloseHandle.argtypes = (ctypes.c_void_p,)
    handle = kernel.CreateMutexW(None, False, mutex_name)
    if not handle:
        raise OSError("Cannot create query mutex")
    owned = False
    try:
        code = kernel.WaitForSingleObject(handle, 0)
        owned = code in (0, 0x80)
        if not owned:
            if code == 0x102:
                raise BlockingIOError("Another cooperating process is querying")
            raise OSError(f"Device mutex wait failed: {code}")
        yield
    finally:
        if owned:
            kernel.ReleaseMutex(handle)
        kernel.CloseHandle(handle)


class TargetQuery:
    """Clean-room whitelist HID query runner supporting nordic52, nordic54, evision_nearlink, and nano_ff05."""

    def __init__(
        self,
        enumerate_fn=None,
        device_factory=None,
        guard=None,
        *,
        registry: DeviceRegistry | None = None,
        binding_store: BindingStore | None = None,
        legacy_history_probe=None,
        transport: HidTransport | None = None,
    ):
        self.registry = registry or _DEFAULT_REGISTRY
        self.binding_store = binding_store or BindingStore(BINDINGS_PATH)
        self.legacy_history_probe = legacy_history_probe or has_legacy_f1_v1_history
        self.transport = transport or HidTransport(
            enumerate_fn=enumerate_fn,
            device_factory=device_factory,
        )
        self.guard = guard or device_guard
        self._cid_mid_cache: dict[tuple[str, str], tuple[int, int]] = {}

    @staticmethod
    def _hit_uid(hit):
        receiver, _, matched = hit
        target = matched[0]
        return make_device_uid(receiver.vid, receiver.pid, target.get("serial_number"), target["path"])[0]

    def _select_receiver_hit(self, devices: list[dict], *, only_uid: str | None = None):
        """Return a query or confirmation target, plus a fallback for interface errors."""
        hits = self.transport.enumerate_whitelisted(self.registry.receiver_list(), devices=devices)
        if not hits:
            return None, None
        bindings = self.binding_store.load_all()
        links = self.binding_store.load_links()
        ready = []
        first_ready = first_bound = first_confirmation = None
        for hit in hits:
            receiver, _, matched = hit
            codec = get_codec(receiver.protocol_family)
            if len(matched) != 1 or codec.protocol_status != "ready":
                continue
            uid = self._hit_uid(hit)
            if only_uid is not None and (uid != only_uid or receiver.link_role != "wireless_dongle"):
                continue
            binding = bindings.get(uid)
            is_bound = (
                binding is not None
                and binding.selected_model_id in receiver.candidate_model_ids
                and self.registry.get_model(binding.selected_model_id) is not None
            )
            # A receiver waiting for confirmation must not block a queryable interface.
            if codec.feature_request and receiver.shared_pid_collision and not is_bound:
                if first_confirmation is None:
                    first_confirmation = hit
                continue
            ready.append((uid, hit))
            link = links.get(uid)
            linked_wired = (
                link is not None and uid == link.wired_uid and receiver.link_role == "wired_usb"
                and link.wired_model_id in receiver.candidate_model_ids
                and (binding is None or binding.selected_model_id == link.wired_model_id)
            )
            if (is_bound or linked_wired) and first_bound is None:
                first_bound = (uid, hit)
            if first_ready is None:
                first_ready = (uid, hit)

        chosen = first_bound or first_ready
        if chosen is None:
            return (None, None) if only_uid is not None else (first_confirmation, hits[0])
        selected_uid, selected = chosen
        if only_uid is not None or selected[0].link_role != "wireless_dongle":
            return selected, hits[0]

        link = links.get(selected_uid)
        if link is not None and link.wireless_uid == selected_uid:
            usb_hits = [
                hit for uid, hit in ready
                if uid == link.wired_uid and hit[0].link_role == "wired_usb"
                and link.wired_model_id in hit[0].candidate_model_ids
            ]
            usb_binding = bindings.get(link.wired_uid)
            wireless_binding = bindings.get(selected_uid)
            if (
                len(usb_hits) == 1
                and (usb_binding is None or usb_binding.selected_model_id == link.wired_model_id)
                and (wireless_binding is None or wireless_binding.selected_model_id == link.wireless_model_id)
            ):
                return usb_hits[0], None
        elif first_bound is not None and selected[0].protocol_family == "holtek_nano8k":
            # Retain the existing same-model Holtek preference for unlinked devices.
            model_id = bindings[selected_uid].selected_model_id
            for uid, wired_hit in ready:
                wired = wired_hit[0]
                if (
                    uid not in links
                    and wired.protocol_family == "holtek_nano8k"
                    and wired.link_role == "wired_usb"
                    and not wired.shared_pid_collision
                    and wired.candidate_model_ids == (model_id,)
                ):
                    return wired_hit, None
        return selected, hits[0]

    def __call__(self, query_id, mode, cancel):
        event = self._query(query_id, mode, cancel)
        if (
            cancel.is_set() or event["link_mode"] != "wired_usb"
            or event["outcome"] not in (
                "device_changed", "receiver_absent", "open_error", "write_error", "read_error", "io_error", "timeout"
            )
        ):
            return event
        link = self.binding_store.load_links().get(event["device_uid"])
        if link is None or event["device_uid"] != link.wired_uid or event["model_id"] != link.wired_model_id:
            return event
        wireless = self._query(query_id, mode, cancel, only_uid=link.wireless_uid)
        if wireless["device_uid"] != link.wireless_uid and wireless["outcome"] != "cancelled":
            return event
        wireless["started_at"] = event["started_at"]
        wireless["elapsed_ms"] = round(event["elapsed_ms"] + wireless["elapsed_ms"], 2)
        return wireless

    def _query(self, query_id, mode, cancel, *, only_uid: str | None = None):
        started = time.monotonic()
        event = dict(
            query_id=query_id,
            mode=mode,
            manual=mode == "manual",
            started_at=datetime.now().astimezone(),
            at=None,
            receiver_visibility="unknown",
            outcome="internal_error",
            connected=False,
            receiver=None,
            percent=None,
            voltage_mv=None,
            voltage_raw=None,
            voltage_validation="unknown",
            charging=None,
            charging_state=CHARGING_STATE_UNKNOWN,
            packet_valid=False,
            percent_valid=False,
            status_byte=None,
            link_byte=None,
            device_id=None,
            device_uid=None,
            device_identity_basis="unknown",
            vid_pid=None,
            model_id=None,
            model_display_name="未检测到已适配设备",
            brand="ATK-Pulse",
            name="未检测到已适配设备",
            verification_tier="catalog_only",
            calibration_status="uncalibrated",
            lut_profile_id=None,
            protocol_family=None,
            link_mode="unknown",
            binding_state="unknown",
            candidate_models=[],
            recommended_model_id=None,
            unregistered_ecosystem_vid_pids=[],
            cid_mid=None,
            battery_source_mode="firmware_reported",
            response_freshness="unverified",
            device_measured_at=None,
        )
        phase = "enumeration"
        try:
            if cancel.is_set():
                event["outcome"] = "cancelled"
                return event

            all_devices = self.transport.enumerate_all()
            hit, interface_fallback = self._select_receiver_hit(all_devices, only_uid=only_uid)
            if hit is None:
                # Catalog IDs are absent from the query whitelist. Here we use
                # only the enumeration snapshot, before resolving a HID path.
                pending_devices = self.registry.match_pending_devices(
                    f"{d['vendor_id']:04X}:{d['product_id']:04X}"
                    for d in all_devices
                    if isinstance(d.get("vendor_id"), int) and isinstance(d.get("product_id"), int)
                )
                if pending_devices:
                    pending = pending_devices[0]
                    event.update(
                        outcome="protocol_pending_capture",
                        receiver_visibility="present",
                        receiver=True,
                        vid_pid=pending.vid_pid,
                        brand=pending.brand,
                        model_display_name=pending.display_name,
                        name=pending.display_name,
                        protocol_family=pending.protocol_family,
                        link_mode=pending.link_role,
                        binding_state="pending_protocol",
                    )
                    return event
                hit = interface_fallback
            if hit is None:
                event.update(
                    receiver_visibility="absent",
                    receiver=False,
                    outcome="receiver_absent",
                    unregistered_ecosystem_vid_pids=find_unregistered_ecosystem_vid_pids(all_devices, self.registry),
                )
                return event

            receiver, vid_pid_devs, matches = hit
            event.update(
                receiver_visibility="present",
                receiver=True,
                vid_pid=receiver.vid_pid,
                protocol_family=receiver.protocol_family,
                link_mode=receiver.link_role,
            )
            log.info(
                "query=%s receiver=%s collections=%s matched=%s",
                query_id,
                receiver.vid_pid,
                len(vid_pid_devs),
                len(matches),
            )
            if len(matches) != 1:
                event["outcome"] = "interface_not_found" if not matches else "ambiguous_interface"
                return event

            target = matches[0]
            path = target["path"]
            path_bytes = path if isinstance(path, bytes) else str(path).encode("utf-8")
            event["collection_path_hash"] = hashlib.sha256(path_bytes).hexdigest()[:16]

            device_uid, identity_basis = make_device_uid(
                receiver.vid,
                receiver.pid,
                target.get("serial_number"),
                path,
            )
            resolved = resolve_binding(
                receiver,
                device_uid,
                identity_basis,
                self.registry,
                self.binding_store,
                has_legacy_f1_v1_history=bool(self.legacy_history_probe()),
            )
            candidates_payload = [
                dict(
                    model_id=m.model_id,
                    brand=m.brand,
                    display_name=m.display_name,
                    verification_tier=m.verification_tier,
                    calibration_status=m.calibration_status,
                    lut_profile_id=m.lut_profile_id,
                )
                for m in resolved.candidate_models
            ]
            bound_model = resolved.bound_model
            display_name = (
                bound_model.display_name
                if bound_model is not None
                else f"{receiver.vid_pid} (待确认型号)"
            )
            event.update(
                device_id=device_uid,
                device_uid=device_uid,
                device_identity_basis=identity_basis,
                binding_state=resolved.binding_state,
                candidate_models=candidates_payload,
                recommended_model_id=resolved.recommended_model_id,
                model_id=bound_model.model_id if bound_model is not None else None,
                model_display_name=display_name,
                name=display_name,
                brand=bound_model.brand if bound_model is not None else "ATK",
                verification_tier=bound_model.verification_tier if bound_model is not None else "catalog_only",
                calibration_status=bound_model.calibration_status if bound_model is not None else "uncalibrated",
                lut_profile_id=bound_model.lut_profile_id if bound_model is not None else None,
            )

            codec = get_codec(receiver.protocol_family)
            if codec.feature_request and receiver.shared_pid_collision and resolved.binding_state != "bound":
                event["outcome"] = "model_confirmation_required"
                return event
            wired = receiver.link_role == "wired_usb"
            request = codec.build_request(wired=wired)
            if request is None or resolved.binding_state == "pending_protocol":
                event["outcome"] = "protocol_pending_capture"
                return event

            phase = "transaction"
            mutex_name = f"Local\\ATK_Pulse_{receiver.vid:04X}_{receiver.pid:04X}_query"
            with self.guard(mutex_name):
                raw_reply, tx_err = self.transport.transact(
                    path,
                    request,
                    codec.response_length,
                    cancel_event=cancel,
                    query_id=query_id,
                    drain_before_write=True,
                    response_matcher=codec.make_response_matcher(wired=wired),
                    **({"feature_request": True, "read_timeout_ms": 700} if codec.feature_request else {}),
                )
                received_at = datetime.now().astimezone()
                if cancel.is_set() or tx_err == "cancelled":
                    event["outcome"] = "cancelled"
                    return event

                phase = "enumeration"
                current_all = self.transport.enumerate_all()
                current_vid_pid = self.transport.filter_for_receiver(current_all, receiver)
                current_matches = self.transport.match_collections(current_all, receiver)
                if not any(d.get("path") == path for d in current_matches):
                    event.update(
                        receiver=bool(current_vid_pid),
                        receiver_visibility="present" if current_vid_pid else "absent",
                        outcome="device_changed" if current_vid_pid else "receiver_absent",
                    )
                    return event

                if tx_err is not None:
                    event["outcome"] = tx_err
                    return event

                reading = codec.parse_response(raw_reply, wired=wired)
                event.update(
                    packet_valid=reading.packet_valid,
                    percent_valid=reading.percent_valid,
                    voltage_raw=reading.voltage_raw,
                    voltage_validation=reading.voltage_validation,
                    status_byte=reading.status_byte,
                    link_byte=reading.link_byte,
                    charging=None,
                    charging_state=CHARGING_STATE_UNKNOWN,
                )
                if reading.present and reading.percent_valid:
                    if bound_model is not None and bound_model.lut_profile_id:
                        src_mode = (
                            "voltage_lut_1pct"
                            if reading.voltage_mv is not None
                            else "firmware_fallback_no_voltage"
                        )
                    else:
                        src_mode = "firmware_reported"

                    if (
                        receiver.protocol_family in ("nordic52", "nordic54")
                        and receiver.link_role == "wireless_dongle"
                        and not cancel.is_set()
                    ):
                        cache_key = (device_uid, event["collection_path_hash"])
                        cid_cmd = 0x10 if receiver.protocol_family == "nordic52" else 0x4A
                        if cache_key not in self._cid_mid_cache and hasattr(codec, "build_cid_mid_request"):
                            try:
                                req_id = codec.build_cid_mid_request()
                                raw_id, id_err = self.transport.transact(
                                    path,
                                    req_id,
                                    codec.response_length,
                                    cancel_event=cancel,
                                    query_id=query_id,
                                    read_timeout_ms=250,
                                    write_delay_s=0.02,
                                    drain_before_write=False,
                                    response_matcher=codec.make_response_matcher(wired=False, command=cid_cmd),
                                )
                                if id_err is None:
                                    parsed_cm = codec.parse_cid_mid_response(raw_id)
                                    if parsed_cm is not None:
                                        self._cid_mid_cache[cache_key] = parsed_cm
                            except Exception:
                                log.debug(
                                    "query=%s optional %#x CID/MID read skipped",
                                    query_id,
                                    cid_cmd,
                                    exc_info=True,
                                )

                        cached_cm = self._cid_mid_cache.get(cache_key)
                        if cached_cm is not None:
                            cid, mid = cached_cm
                            event["cid_mid"] = f"{cid},{mid}"
                            cid_model = (
                                self.registry.lookup_compx_cid_mid(cid, mid, vid_pid=receiver.vid_pid)
                                if receiver.protocol_family == "nordic52"
                                else self.registry.lookup_bitmouse_cid_mid(cid, mid)
                            )
                            if cid_model is not None:
                                if resolved.binding_state == "bound":
                                    pass
                                elif resolved.binding_state == "ambiguous_unbound":
                                    if cid_model.lut_profile_id is not None:
                                        event["recommended_model_id"] = cid_model.model_id
                                    else:
                                        event.update(
                                            model_id=cid_model.model_id,
                                            model_display_name=cid_model.display_name,
                                            name=cid_model.display_name,
                                            brand=cid_model.brand,
                                            verification_tier=cid_model.verification_tier,
                                            calibration_status=cid_model.calibration_status,
                                            lut_profile_id=None,
                                            binding_state="cid_mid_resolved",
                                        )
                                        src_mode = "firmware_reported"
                                else:
                                    event.update(
                                        model_id=cid_model.model_id,
                                        model_display_name=cid_model.display_name,
                                        name=cid_model.display_name,
                                        brand=cid_model.brand,
                                        verification_tier=cid_model.verification_tier,
                                        calibration_status=cid_model.calibration_status,
                                        lut_profile_id=cid_model.lut_profile_id,
                                    )
                                    if cid_model.lut_profile_id:
                                        src_mode = (
                                            "voltage_lut_1pct"
                                            if reading.voltage_mv is not None
                                            else "firmware_fallback_no_voltage"
                                        )
                                    else:
                                        src_mode = "firmware_reported"

                    event.update(
                        outcome="success",
                        connected=True,
                        percent=reading.percent,
                        voltage_mv=reading.voltage_mv,
                        battery_source_mode=src_mode,
                        at=received_at,
                    )
                else:
                    event["outcome"] = reading.failure_reason or "invalid_response"

        except BlockingIOError as exc:
            event.update(outcome="device_busy", error=str(exc))
        except OSError as exc:
            event.update(outcome="enumeration_error" if phase == "enumeration" else "io_error", error=str(exc))
            if phase == "enumeration":
                event.update(receiver_visibility="unknown", receiver=None)
        except Exception as exc:
            event.update(outcome="internal_error", error=f"{type(exc).__name__}: {exc}")
            log.exception("query=%s unexpected error", query_id)
        finally:
            event["completed_at"] = datetime.now().astimezone()
            if event["at"] is None:
                event["at"] = event["completed_at"]
            event["elapsed_ms"] = round((time.monotonic() - started) * 1000, 2)
            log.info(
                "query=%s mode=%s visibility=%s outcome=%s elapsed_ms=%s",
                query_id,
                mode,
                event["receiver_visibility"],
                event["outcome"],
                event["elapsed_ms"],
            )
        return event
