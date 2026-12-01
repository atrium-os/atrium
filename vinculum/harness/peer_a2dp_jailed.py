"""Bumble sink for the jailed B5 gate. The gate signals when both players run."""
import asyncio
from pathlib import Path
import sys

from bumble import a2dp, avc, avdtp, avrcp
from bumble.device import Device
from bumble.hci import Address
from bumble.keys import MemoryKeyStore
from bumble.pairing import PairingConfig, PairingDelegate
from bumble.transport import open_transport
from peer_a2dp_sink import PACKETS, check_capture


class Consent(PairingDelegate):
    async def compare_numbers(self, number, digits):
        return True


async def run(transport, rate, capture):
    async with await open_transport(transport) as (src, dst):
        dev = Device.with_hci("B5 headphones", Address("F0:F1:F2:F3:F4:02"), src, dst)
        dev.classic_enabled = True
        dev.le_enabled = False
        consent = Consent(io_capability=PairingDelegate.DISPLAY_OUTPUT_AND_YES_NO_INPUT)
        dev.pairing_config_factory = lambda _: PairingConfig(sc=True, mitm=True, bonding=True, delegate=consent)
        dev.sdp_service_records = {
            0x10001: a2dp.make_audio_sink_service_sdp_records(0x10001),
            0x10002: avrcp.ControllerServiceSdpRecord(0x10002).to_service_attributes(),
        }
        avrcp_protocol = avrcp.Protocol()
        avrcp_protocol.listen(dev)
        codec, selected = ("11150235", "11153333") if rate == 48000 else ("22150223", "22152323")
        closed = asyncio.Event()
        started = asyncio.Event()
        full = asyncio.Event()
        packets = []
        state = {"protocol": None, "endpoint": None}

        def packet(p):
            if not full.is_set() and capture.exists():
                packets.append(p)
                if len(packets) == PACKETS:
                    full.set()

        configs = []
        delay_caps = []
        @avdtp.Listener.for_device(dev).on("connection")
        def connected(protocol):
            print("AVDTP connected", flush=True)
            endpoint = protocol.add_sink(avdtp.MediaCodecCapabilities(
                avdtp.AVDTP_AUDIO_MEDIA_TYPE, a2dp.A2DP_SBC_CODEC_TYPE,
                a2dp.SbcMediaCodecInformation.from_bytes(bytes.fromhex(codec))))
            endpoint.capabilities.append(
                avdtp.ServiceCapabilities(avdtp.AVDTP_DELAY_REPORTING_SERVICE_CATEGORY)
            )
            state["protocol"] = protocol
            state["endpoint"] = endpoint

            def configured():
                configs.extend(bytes(c.media_codec_information).hex() for c in endpoint.configuration
                               if isinstance(c, avdtp.MediaCodecCapabilities))
                delay_caps.extend(
                    c.service_category for c in endpoint.configuration
                    if c.service_category == avdtp.AVDTP_DELAY_REPORTING_SERVICE_CATEGORY
                )

            def on_start():
                print("AVDTP started", flush=True)
                started.set()

            endpoint.on("configuration", configured)
            endpoint.on("start", on_start)
            endpoint.on("rtp_packet", packet)
            endpoint.on("rtp_channel_close", closed.set)

        await dev.power_on()
        dev.keystore = MemoryKeyStore()
        await dev.set_connectable(True)
        print("Classic address", dev.public_address.to_string(with_type_qualifier=False), flush=True)
        await started.wait()
        protocol = state["protocol"]
        endpoint = state["endpoint"]
        remote_seid = endpoint.stream.remote_endpoint.seid
        await protocol.send_command(avdtp.DelayReport_Command(remote_seid, 1500))
        print("DelayReport accepted 1500", flush=True)
        await full.wait()
        if configs != [selected]:
            raise ValueError(f"unexpected SBC configurations: {configs}")
        if delay_caps != [avdtp.AVDTP_DELAY_REPORTING_SERVICE_CATEGORY]:
            raise ValueError(f"missing Delay Reporting in configuration: {delay_caps}")
        check_capture(packets, rate, bytes.fromhex(selected)[-1], rate == 48000, (6000, 9000))
        print("Tone verified", flush=True)
        await protocol.send_command(avdtp.DelayReport_Command(remote_seid, 2500))
        print("DelayReport accepted 2500", flush=True)
        await avrcp_protocol.connect(protocol.l2cap_channel.connection)
        for key in (
            avc.PassThroughCommandFrame.OperationId.PAUSE,
            avc.PassThroughCommandFrame.OperationId.PLAY,
        ):
            for pressed in (True, False):
                resp = await avrcp_protocol.send_key_event(key, pressed)
                if resp.response != avc.ResponseFrame.ResponseCode.ACCEPTED:
                    raise ValueError(f"unexpected AVRCP response for {key} ({pressed}): {resp}")
        print("AVRCP Play/Pause accepted", flush=True)
        await closed.wait()
        print("Media channel released", flush=True)


if __name__ == "__main__":
    asyncio.run(asyncio.wait_for(run(sys.argv[1], int(sys.argv[2]), Path(sys.argv[3])), 180))
