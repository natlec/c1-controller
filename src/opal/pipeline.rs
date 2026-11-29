//! The DepthAI pipeline the firmware is asked to run: an XLink input named
//! `control`, feeding the colour camera, whose video output feeds the UVC
//! webcam node.
//!
//! The schema follows c1-tune by Ryan Kirkman (MIT licence). The test compares
//! the encoded request with a fixture generated from DepthAI's own headers. The
//! firmware rejects or silently misinterprets anything else.

use super::libnop;
use super::rpc::{self, Value};

/// Properties of the `ColorCamera` node.
pub struct Camera {
    /// The camera's initial state, as an encoded `RawCameraControl`.
    pub initial_control: Vec<u8>,
    pub resolution: i32,
    pub video_size: (i32, i32),
    /// ISP scaling as `[h_num, h_den, v_num, v_den]`. All zeros disables
    /// scaling.
    pub isp_scale: [i32; 4],
    pub board_socket: i32,
    pub interleaved: bool,
    pub orientation: i32,
    /// Whether the UVC node drives the camera's status LED.
    pub status_light: bool,
    pub control_max_size: u32,
    pub xlink_chunk_size: i64,
}

impl Camera {
    /// The configuration Opal's own software uses, with output size `size`.
    ///
    /// The sensor always runs in its 4K mode. For smaller sizes the ISP scales
    /// the picture down.
    pub fn opal(initial_control: Vec<u8>, size: (u16, u16)) -> Self {
        let isp_scale = match size.1 {
            2160 => [0; 4],
            1440 => [2, 3, 2, 3],
            720 => [1, 3, 1, 3],
            _ => [1, 2, 1, 2],
        };
        let mut camera = Self::opal_1080p(initial_control);
        camera.video_size = (size.0.into(), size.1.into());
        camera.isp_scale = isp_scale;
        camera
    }

    fn opal_1080p(initial_control: Vec<u8>) -> Self {
        // The sensor's 1080p mode is the only one that could exceed 30 fps, but
        // on the IMX582 revision of the camera selecting it crashes the
        // firmware.
        const RESOLUTION_4K: i32 = 2;
        const ROTATE_180: i32 = 3; // the sensor is mounted upside down
        Self {
            initial_control,
            resolution: RESOLUTION_4K,
            video_size: (1920, 1080),
            isp_scale: [1, 2, 1, 2],
            board_socket: 0,
            interleaved: false,
            orientation: ROTATE_180,
            status_light: true,
            control_max_size: 1024,
            xlink_chunk_size: 0,
        }
    }
}

/// Encodes the `setPipelineSchema` RPC request for `camera`.
pub fn schema_request(camera: &Camera) -> Vec<u8> {
    rpc::request("setPipelineSchema", vec![schema(camera)])
}

fn schema(camera: &Camera) -> Value {
    const SENDER: i64 = 0;
    const RECEIVER: i64 = 3;
    let output = |name| io(name, SENDER, false, false);
    // Nodes and their inputs and outputs are listed in the order DepthAI's host
    // library emits them.
    let nodes = vec![
        node(
            2,
            "UVC",
            uvc_properties(camera.status_light),
            vec![io("in", RECEIVER, true, true)],
        ),
        node(
            1,
            "ColorCamera",
            camera_properties(camera),
            vec![
                output("isp"),
                output("still"),
                output("preview"),
                output("video"),
                output("raw"),
                io("inputControl", RECEIVER, true, false),
                io("inputConfig", RECEIVER, false, false),
            ],
        ),
        node(
            0,
            "XLinkIn",
            input_properties("control", camera.control_max_size),
            vec![output("out")],
        ),
    ];
    Value::map([
        (
            "connections",
            Value::Array(vec![
                connection(0, "out", 1, "inputControl"),
                connection(1, "video", 2, "in"),
            ]),
        ),
        (
            "globalProperties",
            Value::map([
                ("calibData", Value::Null),
                ("cameraTuningBlobSize", Value::Null),
                ("cameraTuningBlobUri", Value::str("")),
                ("imageManipAdjustCmxSize", Value::Int(0)),
                ("leonCssFrequencyHz", Value::Float(700_000_000.0)),
                ("leonMssFrequencyHz", Value::Float(700_000_000.0)),
                ("pipelineName", Value::Null),
                ("pipelineVersion", Value::Null),
                ("xlinkChunkSize", Value::Int(camera.xlink_chunk_size)),
            ]),
        ),
        ("nodes", Value::Array(nodes)),
    ])
}

fn node(
    id: i64,
    name: &str,
    properties: Vec<u8>,
    connectors: Vec<Value>,
) -> Value {
    let properties =
        properties.into_iter().map(|byte| Value::Int(byte.into())).collect();
    Value::Array(vec![
        Value::Int(id),
        Value::map([
            ("id", Value::Int(id)),
            ("ioInfo", Value::Array(connectors)),
            ("name", Value::str(name)),
            ("properties", Value::Array(properties)),
        ]),
    ])
}

/// Describes one input or output of a node.
fn io(name: &str, kind: i64, blocking: bool, wait_for_message: bool) -> Value {
    Value::Array(vec![
        Value::Array(vec![Value::str(""), Value::str(name)]),
        Value::map([
            ("blocking", Value::Bool(blocking)),
            ("group", Value::str("")),
            ("name", Value::str(name)),
            ("queueSize", Value::Int(8)),
            ("type", Value::Int(kind)),
            ("waitForMessage", Value::Bool(wait_for_message)),
        ]),
    ])
}

fn connection(from: i64, output: &str, to: i64, input: &str) -> Value {
    Value::map([
        ("node1Id", Value::Int(from)),
        ("node1Output", Value::str(output)),
        ("node1OutputGroup", Value::str("")),
        ("node2Id", Value::Int(to)),
        ("node2Input", Value::str(input)),
        ("node2InputGroup", Value::str("")),
    ])
}

fn input_properties(stream: &str, max_size: u32) -> Vec<u8> {
    let mut out = Vec::new();
    libnop::structure(&mut out, 3);
    libnop::string(&mut out, stream);
    libnop::uint(&mut out, max_size.into());
    libnop::uint(&mut out, 8); // frames kept
    out
}

/// Encodes the UVC node's properties: GPIO levels to set at start-up, when a
/// stream starts, and when it stops.
fn uvc_properties(status_light: bool) -> Vec<u8> {
    const PINS: [i64; 3] = [58, 37, 34];
    let mut out = Vec::new();
    libnop::structure(&mut out, 3);
    for level in [0, 1, 0] {
        let levels = PINS.map(|pin| (pin, level));
        libnop::int_map(&mut out, if status_light { &levels } else { &[] });
    }
    out
}

fn camera_properties(camera: &Camera) -> Vec<u8> {
    let mut out = Vec::new();
    libnop::structure(&mut out, 24);
    out.extend_from_slice(&camera.initial_control);
    libnop::sint(&mut out, camera.board_socket.into());
    libnop::sint(&mut out, camera.orientation.into());
    libnop::sint(&mut out, 0); // colour order BGR
    libnop::boolean(&mut out, camera.interleaved);
    libnop::boolean(&mut out, false); // 16-bit float output
    libnop::uint(&mut out, 300); // preview height
    libnop::uint(&mut out, 300); // preview width
    libnop::sint(&mut out, camera.video_size.0.into());
    libnop::sint(&mut out, camera.video_size.1.into());
    libnop::sint(&mut out, -1); // still width
    libnop::sint(&mut out, -1); // still height
    libnop::sint(&mut out, camera.resolution.into());
    // Frames per second. 30 is the maximum for the 4K sensor mode.
    libnop::float(&mut out, 30.0);
    libnop::float(&mut out, -1.0); // sensor crop x: centred
    libnop::float(&mut out, -1.0); // sensor crop y: centred
    libnop::boolean(&mut out, true); // preview keeps aspect ratio
    libnop::boolean(&mut out, false); // raw stream metadata only
    libnop::boolean(&mut out, false); // raw phase-detect windows
    for _ in 0..4 {
        libnop::uint(&mut out, 0); // phase-detect offsets and window
    }
    libnop::structure(&mut out, 4);
    for part in camera.isp_scale {
        libnop::sint(&mut out, part.into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opal::control;

    /// DepthAI's untouched defaults, which the fixture was made from.
    #[test]
    fn schema_matches_reference() {
        let defaults = Camera {
            initial_control: control::untouched(),
            resolution: 0,
            video_size: (-1, -1),
            isp_scale: [0; 4],
            board_socket: -1,
            interleaved: true,
            orientation: -1,
            status_light: false,
            control_max_size: 5 << 20,
            xlink_chunk_size: -1,
        };
        let request = schema_request(&defaults);
        let expected =
            include_bytes!("fixtures/set_pipeline_schema_request.bin");
        let differs = request.iter().zip(expected).position(|(a, b)| a != b);
        assert_eq!((differs, request.len()), (None, expected.len()));
    }

    #[test]
    fn opal_settings_change_only_what_they_should() {
        let opal = camera_properties(&Camera::opal(
            control::untouched(),
            (1920, 1080),
        ));
        assert_eq!(opal[..2], [0xb9, 24]);
        // 1/2 scale in both directions ends the structure.
        assert_eq!(opal[opal.len() - 6..], [0xb9, 4, 1, 2, 1, 2]);
        // 4K is the sensor's own size, with no scaling.
        let full = Camera::opal(control::untouched(), (3840, 2160));
        assert_eq!((full.video_size, full.isp_scale), ((3840, 2160), [0; 4]));
        assert_eq!(
            Camera::opal(control::untouched(), (2560, 1440)).isp_scale,
            [2, 3, 2, 3]
        );
        assert_eq!(
            Camera::opal(control::untouched(), (1280, 720)).isp_scale,
            [1, 3, 1, 3]
        );
        let lit = uvc_properties(true);
        assert_eq!(lit[..9], [0xb9, 3, 0xbb, 3, 58, 0, 37, 0, 34]);
    }
}
