#[test]
fn oversized_frame_is_a_typed_resource_refusal() {
    let header = [0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0xff, 0xff, 0xff, 0xff, 1, 1, 0x11, 0, 0xff, 0xd9];
    assert!(matches!(super::decode_file(&header), Err(super::DecodeError::Resource(_))));
}

#[test]
fn declared_frame_dimensions_read_progressive_frames_baseline_ones_do_not() {
    let progressive = [0xff, 0xd8, 0xff, 0xc2, 0, 17, 8, 0x4e, 0x20, 0x75, 0x30, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0, 0xff, 0xd9];
    assert_eq!(super::declared_frame_dimensions(&progressive).unwrap(), (30000, 20000, 3));
    assert!(super::frame_dimensions(&progressive).is_err());
    // DHT (0xc4) and DAC (0xcc) share the 0xcN range but are not frames.
    let tables = [0xff, 0xd8, 0xff, 0xc4, 0, 8, 0, 0, 0, 0, 0, 0, 0xff, 0xd9];
    assert!(super::declared_frame_dimensions(&tables).is_err());
}

#[test]
fn progressive_oversized_frame_is_a_typed_resource_refusal() {
    // The whole-image decoder rejects SOF2; the streaming decoder that `decode_file` tries next
    // refuses the frame as a resource while parsing its header, before jpeg-decoder is reached.
    let header = [0xff, 0xd8, 0xff, 0xc2, 0, 17, 8, 0xff, 0xff, 0xff, 0xff, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0, 0xff, 0xd9];
    assert!(matches!(super::decode_file(&header), Err(super::DecodeError::Resource(_))));
}

#[cfg(target_pointer_width = "32")]
#[test]
fn progressive_wrapped_sample_count_is_a_typed_resource_refusal() {
    // 65535 * 21846 * 3 wraps to 65534 only on 32-bit targets, including WebAssembly.
    assert_eq!(65535_u32.wrapping_mul(21846).wrapping_mul(3), 65534);
    let header = [0xff, 0xd8, 0xff, 0xc2, 0, 17, 8, 0x55, 0x56, 0xff, 0xff, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0, 0xff, 0xd9];
    assert!(matches!(super::decode_file(&header), Err(super::DecodeError::Resource(_))));
}

#[test]
fn allocation_failure_keeps_its_kind_independently_of_message_text() {
    let error = super::zeroed(&[usize::MAX, 2], "JPEG component").unwrap_err();
    assert!(super::is_resource_refusal(&error));
    let parser = super::DecodeError::from("cannot allocate is merely parser diagnostic text");
    assert!(!super::is_resource_refusal(&parser));
}
