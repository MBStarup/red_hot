use std::{
    collections::HashMap,
    f32::consts::{PI, TAU},
    fs::read,
    iter,
    mem::size_of,
    time::{SystemTime, UNIX_EPOCH},
};

use ash::vk;
use glb::{AnimationTargetPath, Gltf, SamplerInterpolation};
use img::parse_bmp;
use rand::{RngExt, SeedableRng};

use red_hot::{
    math::{inverse_perspective_matrix, perspective_matrix, Mat4x4, Quaternion, Transform, Vec3},
    renderer::{ImageSize, Mesh, MeshIndex, RedHotImageCreateInfo, Renderer},
};

use winit::{
    event::{DeviceEvent, ElementState, Event, KeyboardInput, MouseButton, VirtualKeyCode, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    platform::run_return::EventLoopExtRunReturn,
    window::WindowBuilder,
};

mod shader_consts;
use shader_consts::{BONES_PER_VERT, SKELETON_SIZE};

//# Anim loading bandaid
// TODO: This is a stupid bandaid fix lmao
#[allow(dead_code)]
#[derive(Clone, Debug, Copy)]
enum Vec3or4Array<'a> {
    Vec3Array(&'a [[f32; 3]]),
    Vec4Array(&'a [[f32; 4]]),
}

impl Vec3or4Array<'_> {
    fn len(&self) -> usize {
        match self {
            Vec3or4Array::Vec3Array(items) => items.len(),
            Vec3or4Array::Vec4Array(items) => items.len(),
        }
    }
}

impl std::ops::Index<usize> for Vec3or4Array<'_> {
    type Output = [f32];

    fn index(&self, index: usize) -> &Self::Output {
        match self {
            Vec3or4Array::Vec3Array(items) => &items[index],
            Vec3or4Array::Vec4Array(items) => &items[index],
        }
    }
}

impl<'a> Into<&'a [[f32; 3]]> for Vec3or4Array<'a> {
    fn into(self) -> &'a [[f32; 3]] {
        match self {
            Vec3or4Array::Vec3Array(items) => items,
            Vec3or4Array::Vec4Array(_) => panic!("whoops this one was a Vec4"),
        }
    }
}

impl<'a> Into<&'a [[f32; 4]]> for Vec3or4Array<'a> {
    fn into(self) -> &'a [[f32; 4]] {
        match self {
            Vec3or4Array::Vec3Array(_) => panic!("whoops this one was a Vec3"),
            Vec3or4Array::Vec4Array(items) => items,
        }
    }
}

#[derive(Clone, Copy)]
struct Object {
    transform: Transform<f32>,
    meshi: MeshIndex,
}

struct AnimatedObject<'a> {
    object: Object,
    animation_handler: AnimationHandler<'a>,
}

//. Each animation for a given animation target is given as a function, A: (f32 -> Vec3 | Vec4)
//. This function is defined via timestamps[] and keyframes[] below
//. A(x), if x is exactly the i'th timestamp, timestamp[i], A(x) = keyframes[i]
//. Else, due to the monotonicity of timestamps, timestamps[i] < x < timestamps[i+1]
//. In this case you find the t, such that x = lerp(timestamps[i], timestamps[i+1], t), and A(x) = lerp(keyframes[i], keyframes[i+1], t)
//. Unless x < timestamps[0] or x > timestamps.last(), in which case, A(x) is keyframes[0] or keframes.last() respectively
struct AnimatedTarget<'a> {
    target: glb::Target,
    timestamps: &'a [f32],
    keyframes: Vec3or4Array<'a>,
    interpolation: SamplerInterpolation,
}

struct Skin<'a> {
    name: String,
    animated_targets: Vec<AnimatedTarget<'a>>,
    inverse_bind_matricies: &'a [Mat4x4<f32>],
    joint_heirachy: Vec<(u32, Option<u32>)>,
}

struct Animation<'a> {
    name: String,
    animated_targets: Vec<AnimatedTarget<'a>>,
    inverse_bind_matricies: &'a [Mat4x4<f32>],
    joint_heirachy: Vec<(u32, Option<u32>, Option<u32>)>, //. Node ID/index, Parent node ID/index (None = root), Inverse binde matrix index (Some nodes are not nessecarely part of the skin's skeleton, but is part of the heirachy?)
}

struct AnimationHandler<'a> {
    animations: &'a Vec<Animation<'a>>,
    current_animation: u8, //. Assumes <= 255 animations
    current_anim_time: f32,
    gltf_header: &'a Gltf,
    gltf_buffer: &'a [u8],
}

fn animations_from_gltf_data<'a>(gltf_header: &Gltf, gltf_buffer: &[u8]) -> Vec<Animation<'a>> {
    assert!(
        gltf_header.skins.len() == 0 || gltf_header.skins[0].joints.len() <= SKELETON_SIZE,
        "Attempted to load skinned mesh \"{:?}\" with {} skin joints, however the maximum skeleton size is {SKELETON_SIZE}",
        gltf_header.skins[0].name,
        gltf_header.skins[0].joints.len()
    );
    iter::once(Animation { name: "Static (Default)".to_owned(), animated_targets: vec![], inverse_bind_matricies: &[], joint_heirachy: vec![] })
        .chain(gltf_header.animations.iter().map(|anim| {
            let animation: Vec<AnimatedTarget<'_>> = anim
                .channels
                .iter()
                .map(|channel| {
                    let sampler_index = channel.sampler as usize;
                    assert!(
                        anim.samplers[sampler_index].interpolation == SamplerInterpolation::LINEAR || anim.samplers[sampler_index].interpolation == SamplerInterpolation::STEP,
                        "Unsupported animation interpolation {:?} in animation {} for channel {:?} of node {} ({:?}); only LINEAR interpolation is supported",
                        anim.samplers[sampler_index].interpolation,
                        anim.name,
                        channel.target.path,
                        channel.target.node,
                        gltf_header.nodes[channel.target.node as usize].name,
                    );

                    let input_accessor = &gltf_header.accessors[anim.samplers[sampler_index].input as usize];
                    let output_accessor = &gltf_header.accessors[anim.samplers[sampler_index].output as usize];

                    assert!(input_accessor.count == output_accessor.count, "Sampler input/output accessor count mismatch",);

                    let input_data_bytes = {
                        let buffer_view = &gltf_header.buffer_views[input_accessor.buffer_view as usize];
                        assert!(
                            buffer_view.byte_stride.is_none(),
                            "Unsupported interleaved buffer view (byte_stride = {:?}); only tightly-packed animation data is supported",
                            buffer_view.byte_stride,
                        );
                        assert!(
                            input_accessor.component_type == glb::ComponentType::FLOAT,
                            "Unsupported accessor component_type {:?}; only FLOAT (5126) is supported for animation data",
                            input_accessor.component_type,
                        );
                        let buffer_start = buffer_view.byte_offset.unwrap_or(0) as usize + input_accessor.byte_offset.unwrap_or(0) as usize;
                        let len = input_accessor.count as usize * size_of::<f32>();
                        &gltf_buffer[buffer_start..buffer_start + len]
                    };
                    let input_data: &[f32] = unsafe { std::slice::from_raw_parts(input_data_bytes.as_ptr() as *const f32, input_data_bytes.len() / (size_of::<f32>())) };

                    let output_data_bytes = {
                        let buffer_view = &gltf_header.buffer_views[output_accessor.buffer_view as usize];
                        assert!(
                            buffer_view.byte_stride.is_none(),
                            "Unsupported interleaved buffer view (byte_stride = {:?}); only tightly-packed animation data is supported",
                            buffer_view.byte_stride,
                        );
                        assert!(
                            input_accessor.component_type == glb::ComponentType::FLOAT,
                            "Unsupported accessor component_type {:?}; only FLOAT (5126) is supported for animation data",
                            input_accessor.component_type,
                        );
                        let buffer_start = buffer_view.byte_offset.unwrap_or(0) as usize + output_accessor.byte_offset.unwrap_or(0) as usize;
                        let component_len = match channel.target.path {
                            AnimationTargetPath::ROTATION => size_of::<[f32; 4]>(),
                            AnimationTargetPath::TRANSLATION | AnimationTargetPath::SCALE => size_of::<[f32; 3]>(),
                            _ => size_of::<f32>(),
                        };
                        let len = output_accessor.count as usize * component_len;
                        &gltf_buffer[buffer_start..buffer_start + len]
                    };

                    // TODO: This is a bandaid fix
                    let output_data: Vec3or4Array;
                    match channel.target.path {
                        AnimationTargetPath::ROTATION => {
                            output_data =
                                Vec3or4Array::Vec4Array(unsafe { std::slice::from_raw_parts(output_data_bytes.as_ptr() as *const [f32; 4], output_data_bytes.len() / (size_of::<[f32; 4]>())) })
                        },
                        AnimationTargetPath::TRANSLATION | AnimationTargetPath::SCALE => {
                            output_data =
                                Vec3or4Array::Vec3Array(unsafe { std::slice::from_raw_parts(output_data_bytes.as_ptr() as *const [f32; 3], output_data_bytes.len() / (size_of::<[f32; 3]>())) })
                        },
                        x => panic!("Unexpected animation target path when parsing animation: {x:?}"),
                    }
                    println!(
                        "Animation: {}, node: {}, channel.target: {:?}, timestamps: {input_data:?}, data: {output_data:?}",
                        anim.name, channel.target.node, channel.target.path
                    );
                    AnimatedTarget {
                        target: glb::Target { node: channel.target.node, path: channel.target.path },
                        interpolation: anim.samplers[sampler_index].interpolation,
                        timestamps: input_data,
                        keyframes: output_data,
                    }
                })
                .collect();

            //# Inverse bind matrix
            let inverse_bind_matrix_accessor = &gltf_header.accessors[gltf_header.skins[0].inverse_bind_matrices.unwrap() as usize];
            let inverse_bind_matrix_data_bytes = gltf_header.access_buffer(&gltf_buffer, inverse_bind_matrix_accessor);
            let inverse_bind_matrix_data_ptr = inverse_bind_matrix_data_bytes.as_ptr() as *const Mat4x4<f32>;
            let inverse_bind_matrix_data_len = inverse_bind_matrix_data_bytes.len() / (size_of::<Mat4x4<f32>>()); // TODO: if this is always vert_count, consider inlining it in the assert
            let inverse_bind_matrix_data: &[Mat4x4<f32>] = unsafe { std::slice::from_raw_parts(inverse_bind_matrix_data_ptr, inverse_bind_matrix_data_len) };

            //# Create joint tree for the joints being animated
            let mut joints = gltf_header.skins[0].joints.clone(); //. Seed with every bone of the skin

            //. Compute the parent-closure of those joints, this is the full set of joinst whose transform is relevant for this animation
            //. Build the heirachy on the fly while computing the closure, as to avoid iterating twice
            let mut i = 0;
            let mut joint_heirachy = Vec::new();

            while i < joints.len() {
                let joint = joints[i];

                let parent = gltf_header.nodes.iter().position(|node| node.children.contains(&joint)); //. Get ID (index)) of first (and assumingly only) node which has this as child, or None if, well, None (root)
                let skin_joint = gltf_header.skins[0].joints.iter().position(|&x| x == joint);
                joint_heirachy.push((joint, parent.map(|x| x as u32), skin_joint.map(|x| x as u32)));

                if let Some(parent) = parent {
                    if !joints.contains(&(parent as u32)) {
                        joints.push(parent as u32); //. Push places it at the end, meaning we will visit this in a future iteration.
                    }
                }

                i += 1;
            }

            Animation { name: anim.name.clone(), animated_targets: animation, inverse_bind_matricies: inverse_bind_matrix_data, joint_heirachy: joint_heirachy }
        }))
        .collect()
}

// NOTE[Animation]: joint_heirachy should include the "parent-closure" of all animated joints
fn animated_skeleton(gltf_header: &Gltf, gltf_buffer: &[u8], Animation { name, animated_targets, inverse_bind_matricies, joint_heirachy }: &Animation, time: f32) -> [Mat4x4<f32>; SKELETON_SIZE] {
    let mut skeleton = vec![Mat4x4::<f32>::unit(); SKELETON_SIZE];
    {
        // TODO[Animation]: JOINTS_0 indexes skin.joints[], inverse_bind_matricies[], and skeleton[] (since the weights use this indexing)
        // TODO[Animation]: skin.joints[i] then indexes nodes[]
        //
        // TODO[Animation]: Instead of Option<skin_joint> in the hierarchy, consider separate vecs for skin joints and the hierarchy
        // TODO[Animation]: Not sold on introducing a separate Skin type, however, removes duplication of inverse_bind_matrices for all animations on a mesh, and conceptually skins and animations are separate and and animation could animate nodes referenced by multiple skins, and a skin be affected by multiple animations
        // TODO[Animation]: Therefore, We coudl have the simple Skin { animations: ... }, or the technically correct skins and animations separate for and both iterated for each instation of some node heirachy
        //
        // TODO[Animation]: Animation evaluation currently builds animated nodes + their ancestors
        // TODO[Animation]: Forward-propagating the entire node hierarchy is an alternative, but may be wasteful

        let mut joint_transforms: Vec<Mat4x4<f32>> = Vec::with_capacity(joint_heirachy.len());
        //. Bones
        {
            let mut parents: Vec<Option<u32>> = Vec::with_capacity(joint_heirachy.len());
            let mut any_has_parent = false;
            for i in 0..joint_heirachy.len() {
                parents.push(joint_heirachy.iter().position(|x| Some(x.0) == joint_heirachy[i].1).map(|x| x as u32));
                if parents[i] != None {
                    any_has_parent = true;
                }
            }

            // NOTE[Correctness]: When no animated targets, anim_time = time % 0.0 = NaN, but this is fine because it's only read inside 'for target in targets', so in this case it won't be read
            // NOTE[Correctness]: When animated targets all have last timestamp 0.0, anim_time = time % 0.0 = NaN, but this is fine because this can only happen when there is only one keyframe, and anim_time is only read in the else of 'if keyframes == 1'
            let anim_time = time.rem_euclid(animated_targets.iter().map(|t| *t.timestamps.last().expect("Animated target had no timestamps")).reduce(f32::max).unwrap_or(0.0));

            //. Calculate the transformation for the bone, relative to it's parent
            for i in 0..joint_heirachy.len() {
                let node = &gltf_header.nodes[joint_heirachy[i].0 as usize]; //. Non-animated targets or even bones, should default to their state in the heireachy, not a default transform
                let mut bone_transform = Transform::<f32> {
                    position: node.translation.map(Vec3::from).unwrap_or(Vec3::zero()),
                    rotation: node.rotation.map(Quaternion::from).unwrap_or(Quaternion::identity()),
                    scale: node.scale.map(Vec3::from).unwrap_or(Vec3::one()),
                };
                for AnimatedTarget { target, interpolation, timestamps, keyframes } in animated_targets.iter().filter(|AnimatedTarget { target, .. }| target.node == joint_heirachy[i].0) {
                    // TODO: there's 100% a more concise, readable, and "correct" way to align these inputs with outputs
                    assert!(keyframes.len() > 0);
                    let mut anim_from = 0;
                    let mut anim_to = 0;
                    let mut lerp_t = 0.0;

                    if keyframes.len() == 1 {
                    } else {
                        while anim_to + 1 < timestamps.len() && anim_time > timestamps[anim_to] {
                            //. If there are more time-"slices" after the current, AND the requested time is after the current slice, move the slice
                            anim_from = anim_to;
                            anim_to += 1;
                        }
                        if anim_time > timestamps[anim_to] {
                            //. If it's past the last slice, clamp to the end
                            anim_from = anim_to;
                        }

                        if anim_from == anim_to || *interpolation == SamplerInterpolation::STEP {
                            lerp_t = 0.0;
                        } else {
                            lerp_t = (anim_time - timestamps[anim_from]) / (timestamps[anim_to] - timestamps[anim_from]);
                        }
                    }
                    match target.path {
                        AnimationTargetPath::TRANSLATION => {
                            bone_transform.position = Vec3::lerp(Into::<&[[f32; 3]]>::into(*keyframes)[anim_from].into(), Into::<&[[f32; 3]]>::into(*keyframes)[anim_to].into(), lerp_t)
                        },
                        AnimationTargetPath::ROTATION => {
                            bone_transform.rotation = Quaternion::nlerp(Into::<&[[f32; 4]]>::into(*keyframes)[anim_from].into(), Into::<&[[f32; 4]]>::into(*keyframes)[anim_to].into(), lerp_t)
                        },
                        AnimationTargetPath::SCALE => {
                            bone_transform.scale = Vec3::lerp(Into::<&[[f32; 3]]>::into(*keyframes)[anim_from].into(), Into::<&[[f32; 3]]>::into(*keyframes)[anim_to].into(), lerp_t)
                        },
                        x => println!("Not animating property: {x:?}"),
                    }
                }
                joint_transforms.push(bone_transform.get_matrix());
            }

            while any_has_parent {
                any_has_parent = false;
                for i in 0..joint_heirachy.len() {
                    if parents[i] != None {
                        let parent = parents[i].unwrap() as usize;
                        joint_transforms[i] = joint_transforms[parent] * joint_transforms[i]; //. Reverse order because of how we store the matrices contra how shaders interpret them
                        parents[i] = parents[parent]; //. If that parent was relative to some other parent, then the transfomration in result[i] is only the transformation relative to that new parent, not "global" yet
                                                      // assert_eq!(parents[i], None, "non ordered bone array"); //. As long as the bone array is ordered from the root, we should only hit this while loop once. This assert was just as a sanity check and can be removed to allow for non ordered bone arrays
                        if parents[i] != None {
                            any_has_parent = true;
                        }
                    }
                }
            }

            for i in 0..joint_heirachy.len() {
                //. First undo the bind pose, then apply the current pose
                if let Some(skin_joint) = joint_heirachy[i].2 {
                    //. Only joints that affect the skin has an inverse bind matrix
                    joint_transforms[i] = joint_transforms[i] * inverse_bind_matricies[skin_joint as usize].transpose();
                }
            }
        }
        for i in 0..joint_transforms.len() {
            if let Some(skin_joint) = joint_heirachy[i].2 {
                //. Only joints that affect the skin are part of the skeleton send to the GPU
                skeleton[skin_joint as usize] = joint_transforms[i];
            }
        }
    }
    return skeleton.try_into().unwrap();
}

//. Given normalized screen coordinates in range [-1.0, 1.-0], returns the corresponding vector from the camera position to the near-plane of the projection matrix
fn screen_to_nearplane_offset((x, y): (f32, f32), camera_transform: &Transform<f32>, inverse_proj_mat: &Mat4x4<f32>) -> Vec3<f32> {
    Vec3 { x, y, z: -1.0 }
        .transform(inverse_proj_mat)
        .transform_affine(&Transform { position: Vec3::zero(), rotation: camera_transform.rotation, scale: Vec3::one() }.get_matrix())
}

//. Given normalized screen coordinates in range [-1.0, 1.-0], returns the corresponding normalized vector from the camera into the perspective view
fn screen_to_direction((x, y): (f32, f32), camera_transform: &Transform<f32>, inverse_proj_mat: &Mat4x4<f32>) -> Vec3<f32> {
    let cursor_in_viewspace = Vec3 { x, y, z: -1.0 }
        .transform(inverse_proj_mat)
        .transform_affine(&Transform { position: Vec3::zero(), rotation: camera_transform.rotation, scale: Vec3::one() }.get_matrix());
    (cursor_in_viewspace).normalize()
}

//# Components & systems

//. One animation and the speed it moves at
#[derive(Clone, Copy)]
struct Gait {
    animation: u8,
    speed: f32,
}

//. Splits the number line at the cut points, one value per partition
struct PartitionMap<T> {
    first: T,            //. Everything below the first cut
    cuts: Vec<(f32, T)>, //. Each value applies from its cut up to the next one
}

impl<T> PartitionMap<T> {
    fn new(first: T, cuts: Vec<(f32, T)>) -> Self {
        assert!(cuts.windows(2).all(|w| w[0].0 < w[1].0), "cuts must be strictly ascending");
        PartitionMap { first, cuts }
    }

    fn get(&self, x: f32) -> &T {
        match self.cuts.partition_point(|(cut, _)| *cut <= x) {
            0 => &self.first,
            i => &self.cuts[i - 1].1,
        }
    }
}

struct RandomWalk {
    heading: f32,              //. Radians around the world Y axis, direction is (sin, 0, cos)
    gaits: PartitionMap<Gait>, //. Partitions of a random roll in [0, 1)
    gait: Gait,
    half_extent: f32, //. Walk box is [-half_extent, half_extent] on x and z (y is up in this world)
    retarget_in: f32, //. Seconds until it picks a new heading/gait
}

impl RandomWalk {
    fn new(gaits: PartitionMap<Gait>, half_extent: f32, rng: &mut rand::rngs::StdRng) -> Self {
        let mut walk = RandomWalk { heading: rng.random_range(0.0..TAU), gait: gaits.first, gaits, half_extent, retarget_in: 0.0 };
        walk.retarget(rng);
        walk
    }

    fn retarget(&mut self, rng: &mut rand::rngs::StdRng) {
        self.heading += rng.random_range(-PI / 2.0..PI / 2.0);
        self.gait = *self.gaits.get(rng.random_range(0.0..1.0));
        self.retarget_in = rng.random_range(1.0..4.0);
    }
}

//. System: advances every animation clock
fn animation_time_system(entities: &mut [AnimatedObject], dt: f32) {
    for entity in entities {
        entity.animation_handler.current_anim_time += dt;
    }
}

//. System: moves, turns and picks the animation for every entity that has a RandomWalk
fn random_walk_system(walks: &mut [(usize, RandomWalk)], entities: &mut [AnimatedObject], rng: &mut rand::rngs::StdRng, dt: f32) {
    for (entity, walk) in walks.iter_mut() {
        let entity = &mut entities[*entity];

        walk.retarget_in -= dt;
        if walk.retarget_in <= 0.0 {
            walk.retarget(rng);
        }

        let step = walk.gait.speed * dt;
        let position = &mut entity.object.transform.position;
        position.x += walk.heading.sin() * step;
        position.z += walk.heading.cos() * step;

        //. Hit the edge of the box: clamp, then turn back towards the middle (with a bit of jitter)
        let half_extent = walk.half_extent;
        if position.x.abs() > half_extent || position.z.abs() > half_extent {
            position.x = position.x.clamp(-half_extent, half_extent);
            position.z = position.z.clamp(-half_extent, half_extent);
            walk.heading = (-position.x).atan2(-position.z) + rng.random_range(-0.5..0.5);
            walk.retarget_in = rng.random_range(1.0..4.0);
        }

        entity.object.transform.rotation = Quaternion::from_axis_rotation(Vec3 { x: 0.0, y: 1.0, z: 0.0 }, walk.heading + PI) * Quaternion::from_axis_rotation(Vec3 { x: 1.0, y: 0.0, z: 0.0 }, PI);
        entity.animation_handler.current_animation = walk.gait.animation;
    }
}

#[rustfmt::skip] macro_rules! include_shader { ($path:literal) => { include_bytes!(concat!(env!("OUT_DIR"), "/shaders/", $path)) }; }

fn texture_atlas_letter_coords(c: char) -> (i32, i32) {
    const ROWS: &[&str] = &["abcdefghijklmnopqrst", "uvxyz1234567890+-?=!", ".:,; {[]}w*\\'^#~/"];

    let c = c.to_ascii_lowercase();

    ROWS.iter()
        .enumerate()
        .find_map(|(row, chars)| chars.chars().position(|x| x == c).map(|col| (col as i32, row as i32)))
        .unwrap_or_else(|| texture_atlas_letter_coords('?')) //. Default to '?' for unknown characters
}

#[rustfmt::skip] fn main() { unsafe { umain() } }
unsafe fn umain() {
    assert_eq!(BONES_PER_VERT, 4, "VertexInputAttributeDescription not generalized");
    println!("Example 99: game");
    let mut window_width: u32 = 1600;
    let mut window_height: u32 = 900;

    #[allow(dead_code)]
    #[derive(Clone, Debug, Copy)]
    #[repr(C)]
    struct DrawUniform {
        _dummy: f32,
    }

    #[allow(dead_code)]
    #[derive(Clone, Debug, Copy)]
    #[repr(C)]
    struct RenderStageUniform {
        view_mat: Mat4x4<f32>,
        proj_mat: Mat4x4<f32>,
        light_view_proj_mat: Mat4x4<f32>,
        light_view_proj_mat2: Mat4x4<f32>,
        light_dir: [f32; 4],
        light_dir2: [f32; 4],
    }

    #[allow(dead_code)]
    #[derive(Clone, Debug, Copy)]
    #[repr(C)]
    struct ShadowStageUniform {
        view_mat: Mat4x4<f32>,
        proj_mat: Mat4x4<f32>,
    }

    #[allow(dead_code)]
    #[derive(Clone, Debug, Copy)]
    #[repr(C)]
    struct AnimatedObjectUniform {
        model_mat: Mat4x4<f32>,
        skeleton: [Mat4x4<f32>; SKELETON_SIZE], //. Hard-coded max bone count for now
        is_light: u32,
    }

    #[allow(dead_code)]
    #[derive(Clone, Debug, Copy)]
    #[repr(C)]
    struct AnimatedVertex {
        pos: [f32; 4],
        normal: [f32; 4],
        color: [f32; 4],
        bones: [u8; BONES_PER_VERT],         //. Indexes of which bones affect this vertex
        bone_weights: [f32; BONES_PER_VERT], //. Weights of how much each of those bones affect
    }

    #[allow(dead_code)]
    #[derive(Clone, Debug, Copy)]
    #[repr(C)]
    struct UiStageUniform {
        is_typing: u32, //? Is u32 the smallest I'm allowed here?
    }

    #[allow(dead_code)]
    #[derive(Clone, Debug, Copy)]
    #[repr(C)]
    struct UiObjectUniform {
        model_mat: Mat4x4<f32>,
        color: Vec3<f32>,
        use_color: u32,
        texture_offset: [f32; 2],
        texture_area: [f32; 2],
    }

    fn animated_vertex_mesh_from_gltf_data<'a>((gltf_header, gltf_buffer): (&Gltf, &'a [u8])) -> Mesh<AnimatedVertex> {
        let mesh = gltf_header.meshes.first().expect("Expected at least one mesh");
        // TODO: use "where" instead, or at least enforce the order
        let position_accessor = &gltf_header.accessors[mesh.primitives[0].attributes.position.expect("Expected a position accessor on model") as usize];
        let normal_accessor = &gltf_header.accessors[mesh.primitives[0].attributes.normal.expect("Expected a normal accessor on model") as usize];

        assert!(
            position_accessor.count == normal_accessor.count,
            "this currently assumes all indecies are shared between all dimensions, i.e. a mesh has one single index buffer, not one per vertex attribute. This does seem to be the case.",
        );
        let vert_count = position_accessor.count as usize;

        // TODO: abstract recast into function
        // TODO: handle cases with interleaved data (i.e. where they have a stride)
        let position_data_bytes = gltf_header.access_buffer(&gltf_buffer, position_accessor);
        let position_data_ptr = position_data_bytes.as_ptr() as *const [f32; 3];
        let position_data_len = position_data_bytes.len() / (size_of::<[f32; 3]>()); // TODO: if this is always vert_count, consider inlining it in the assert
        assert!(vert_count == position_data_len, "expected {vert_count} positions, found {position_data_len}");

        let normal_data_bytes = gltf_header.access_buffer(&gltf_buffer, normal_accessor);
        let normal_data_ptr = normal_data_bytes.as_ptr() as *const [f32; 3];
        let normal_data_len = normal_data_bytes.len() / (size_of::<[f32; 3]>()); // TODO: if this is always vert_count, consider inlining it in the assert
        assert!(vert_count == normal_data_len, "expected {vert_count} normals, found {normal_data_len}");

        let mut verts = Vec::<AnimatedVertex>::with_capacity(vert_count);
        match mesh.primitives[0].attributes.joints_0 {
            Some(acessor_index) => {
                let joints_data_ptr = {
                    let joints_accessor = &gltf_header.accessors[acessor_index as usize];
                    println!("{:?}", joints_accessor.component_type);
                    let joints_data_bytes = gltf_header.access_buffer(&gltf_buffer, joints_accessor);
                    let joints_data_ptr = joints_data_bytes.as_ptr() as *const [u8; 4];
                    let joints_data_len = joints_data_bytes.len() / (size_of::<[u8; 4]>()); // TODO: if this is always vert_count, consider inlining it in the assert
                    assert!(vert_count == joints_data_len, "expected {vert_count} joints, found {joints_data_len}");
                    joints_data_ptr
                };

                let weights_data_ptr = {
                    let weights_accessor = &gltf_header.accessors[mesh.primitives[0].attributes.weights_0.expect("Expected a weigths accessor on model, since it had a joints accessor") as usize];
                    println!("weights_accessor: {weights_accessor:?}");
                    let weights_data_bytes = gltf_header.access_buffer(&gltf_buffer, weights_accessor);
                    let weights_data_ptr = weights_data_bytes.as_ptr() as *const [f32; 4];
                    let weights_data_len = weights_data_bytes.len() / (size_of::<[f32; 4]>()); // TODO: if this is always vert_count, consider inlining it in the assert
                    assert!(vert_count == weights_data_len, "expected {vert_count} weights, found {weights_data_len}");
                    weights_data_ptr
                };

                for vert in 0..vert_count {
                    //? Does this create the struct on stack and then copy, or is it able to be smart and emblace_back due to ownership semantics?
                    let pos3 = unsafe { position_data_ptr.offset(vert as isize).read_unaligned() }; //. This performs a copy maybe?
                    let norm3 = unsafe { normal_data_ptr.offset(vert as isize).read_unaligned() }; //. This performs a copy maybe?
                    let joint4 = unsafe { joints_data_ptr.offset(vert as isize).read_unaligned() }; //. This performs a copy maybe?
                    let weight4 = unsafe { weights_data_ptr.offset(vert as isize).read_unaligned() }; //. This performs a copy maybe?
                    assert!(BONES_PER_VERT == 4, "only support exactly 4 bones per vert at the moment");
                    verts.push(AnimatedVertex {
                        // TODO: make [f32;3] -> [f32;4] function/macro
                        pos: [pos3[0], pos3[1], pos3[2], 1.0],
                        normal: [norm3[0], norm3[1], norm3[2], 0.0],
                        color: [1.0, 0.0, 0.0, 1.0],
                        bones: joint4,
                        bone_weights: weight4,
                    });
                }
            },
            None => {
                //. Not animated
                for vert in 0..vert_count {
                    //? Does this create the struct on stack and then copy, or is it able to be smart and emblace_back due to ownership semantics?
                    let pos3 = unsafe { position_data_ptr.offset(vert as isize).read_unaligned() }; //. This performs a copy maybe?
                    let norm3 = unsafe { normal_data_ptr.offset(vert as isize).read_unaligned() }; //. This performs a copy maybe?
                    assert!(BONES_PER_VERT == 4, "only support exactly 4 bones per vert at the moment");
                    verts.push(AnimatedVertex {
                        // TODO: make [f32;3] -> [f32;4] function/macro
                        pos: [pos3[0], pos3[1], pos3[2], 1.0],
                        normal: [norm3[0], norm3[1], norm3[2], 1.0],
                        color: [1.0, 0.0, 0.0, 1.0],
                        bones: [0, 0, 0, 0],
                        bone_weights: [1.0, 0.0, 0.0, 0.0],
                    });
                }
            },
        }

        let index_accessor = &gltf_header.accessors[mesh.primitives[0].indices.unwrap() as usize];

        let index_data_bytes = gltf_header.access_buffer(&gltf_buffer, index_accessor);
        let index_data_ptr = index_data_bytes.as_ptr() as *const u16;
        let index_data_len = index_data_bytes.len() / (size_of::<u16>() * 1);
        let index_data: &[u16] = unsafe { std::slice::from_raw_parts(index_data_ptr, index_data_len) };

        Mesh { vertices: verts, indices: index_data.iter().map(|&e| e as u32).collect() }
    }

    #[rustfmt::skip]
    let (cube_mesh, inverse_cube_mesh) = {
        let vertices = vec![
            AnimatedVertex { pos: [-1.0, -1.0, -1.0, 1.0], normal: [ 0.0, -1.0,  0.0, 1.0], color: [1.0, 0.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [ 1.0, -1.0, -1.0, 1.0], normal: [ 0.0, -1.0,  0.0, 1.0], color: [1.0, 0.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] }, //. DOWN (LEFT/BACK)
            AnimatedVertex { pos: [-1.0, -1.0,  1.0, 1.0], normal: [ 0.0, -1.0,  0.0, 1.0], color: [1.0, 0.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [ 1.0, -1.0, -1.0, 1.0], normal: [ 0.0, -1.0,  0.0, 1.0], color: [1.0, 0.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [ 1.0, -1.0,  1.0, 1.0], normal: [ 0.0, -1.0,  0.0, 1.0], color: [1.0, 0.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] }, //. DOWN (RIGHT/FRONT)
            AnimatedVertex { pos: [-1.0, -1.0,  1.0, 1.0], normal: [ 0.0, -1.0,  0.0, 1.0], color: [1.0, 0.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [-1.0,  1.0, -1.0, 1.0], normal: [ 0.0,  1.0,  0.0, 1.0], color: [0.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [-1.0,  1.0,  1.0, 1.0], normal: [ 0.0,  1.0,  0.0, 1.0], color: [0.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] }, //. UP (LEFT/FRONT)
            AnimatedVertex { pos: [ 1.0,  1.0,  1.0, 1.0], normal: [ 0.0,  1.0,  0.0, 1.0], color: [0.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [ 1.0,  1.0, -1.0, 1.0], normal: [ 0.0,  1.0,  0.0, 1.0], color: [0.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [-1.0,  1.0, -1.0, 1.0], normal: [ 0.0,  1.0,  0.0, 1.0], color: [0.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] }, //. UP (RIGHT/BACK)
            AnimatedVertex { pos: [ 1.0,  1.0,  1.0, 1.0], normal: [ 0.0,  1.0,  0.0, 1.0], color: [0.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [-1.0, -1.0,  1.0, 1.0], normal: [-1.0,  0.0,  0.0, 1.0], color: [1.0, 1.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [-1.0,  1.0,  1.0, 1.0], normal: [-1.0,  0.0,  0.0, 1.0], color: [1.0, 1.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] }, //. LEFT (FRONT/DOWN)
            AnimatedVertex { pos: [-1.0, -1.0, -1.0, 1.0], normal: [-1.0,  0.0,  0.0, 1.0], color: [1.0, 1.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [-1.0,  1.0,  1.0, 1.0], normal: [-1.0,  0.0,  0.0, 1.0], color: [1.0, 1.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [-1.0,  1.0, -1.0, 1.0], normal: [-1.0,  0.0,  0.0, 1.0], color: [1.0, 1.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] }, //. LEFT (BACK/UP)
            AnimatedVertex { pos: [-1.0, -1.0, -1.0, 1.0], normal: [-1.0,  0.0,  0.0, 1.0], color: [1.0, 1.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [ 1.0,  1.0, -1.0, 1.0], normal: [ 1.0,  0.0,  0.0, 1.0], color: [0.0, 1.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [ 1.0,  1.0,  1.0, 1.0], normal: [ 1.0,  0.0,  0.0, 1.0], color: [0.0, 1.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] }, //. RIGHT (FRONT/UP)
            AnimatedVertex { pos: [ 1.0, -1.0,  1.0, 1.0], normal: [ 1.0,  0.0,  0.0, 1.0], color: [0.0, 1.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [ 1.0, -1.0, -1.0, 1.0], normal: [ 1.0,  0.0,  0.0, 1.0], color: [0.0, 1.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [ 1.0,  1.0, -1.0, 1.0], normal: [ 1.0,  0.0,  0.0, 1.0], color: [0.0, 1.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] }, //. RIGHT (BACK/DOWN)
            AnimatedVertex { pos: [ 1.0, -1.0,  1.0, 1.0], normal: [ 1.0,  0.0,  0.0, 1.0], color: [0.0, 1.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [-1.0, -1.0, -1.0, 1.0], normal: [ 0.0,  0.0, -1.0, 1.0], color: [0.0, 1.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [-1.0,  1.0, -1.0, 1.0], normal: [ 0.0,  0.0, -1.0, 1.0], color: [0.0, 1.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] }, //. BACK (LEFT/DOWN)
            AnimatedVertex { pos: [ 1.0, -1.0, -1.0, 1.0], normal: [ 0.0,  0.0, -1.0, 1.0], color: [0.0, 1.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [-1.0,  1.0, -1.0, 1.0], normal: [ 0.0,  0.0, -1.0, 1.0], color: [0.0, 1.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [ 1.0,  1.0, -1.0, 1.0], normal: [ 0.0,  0.0, -1.0, 1.0], color: [0.0, 1.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] }, //. BACK (RIGHT/UP)
            AnimatedVertex { pos: [ 1.0, -1.0, -1.0, 1.0], normal: [ 0.0,  0.0, -1.0, 1.0], color: [0.0, 1.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [ 1.0,  1.0,  1.0, 1.0], normal: [ 0.0,  0.0,  1.0, 1.0], color: [1.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [-1.0,  1.0,  1.0, 1.0], normal: [ 0.0,  0.0,  1.0, 1.0], color: [1.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] }, //. FRONT (LEFT/UP)
            AnimatedVertex { pos: [-1.0, -1.0,  1.0, 1.0], normal: [ 0.0,  0.0,  1.0, 1.0], color: [1.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [ 1.0, -1.0,  1.0, 1.0], normal: [ 0.0,  0.0,  1.0, 1.0], color: [1.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [ 1.0,  1.0,  1.0, 1.0], normal: [ 0.0,  0.0,  1.0, 1.0], color: [1.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] }, //. FRONT (RIGHT/DOWN)
            AnimatedVertex { pos: [-1.0, -1.0,  1.0, 1.0], normal: [ 0.0,  0.0,  1.0, 1.0], color: [1.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
        ];
        let indices: Vec<u32> = (0..vertices.len() as u32).collect();
        (Mesh::<AnimatedVertex> {vertices: vertices.clone(), indices: indices.clone()}, Mesh::<AnimatedVertex> {vertices: vertices.into_iter().rev().map(|v| AnimatedVertex{ pos: v.pos , normal: [-v.normal[0], -v.normal[1], -v.normal[2], 1.0], color: v.color, bones: v.bones, bone_weights: v.bone_weights }).collect(), indices})
    };

    #[rustfmt::skip]
    let plane_mesh = {
        let vertices = vec![
            AnimatedVertex { pos: [-1.0,  1.0,  1.0, 1.0], normal: [ 0.0,  1.0,  0.0, 1.0], color: [0.0, 0.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [-1.0,  1.0, -1.0, 1.0], normal: [ 0.0,  1.0,  0.0, 1.0], color: [0.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] }, //. UP (LEFT/FRONT)
            AnimatedVertex { pos: [ 1.0,  1.0,  1.0, 1.0], normal: [ 0.0,  1.0,  0.0, 1.0], color: [1.0, 0.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [-1.0,  1.0, -1.0, 1.0], normal: [ 0.0,  1.0,  0.0, 1.0], color: [0.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
            AnimatedVertex { pos: [ 1.0,  1.0, -1.0, 1.0], normal: [ 0.0,  1.0,  0.0, 1.0], color: [1.0, 0.0, 1.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] }, //. UP (RIGHT/BACK)
            AnimatedVertex { pos: [ 1.0,  1.0,  1.0, 1.0], normal: [ 0.0,  1.0,  0.0, 1.0], color: [1.0, 0.0, 0.0, 1.0], bones: [0, 0, 0, 0], bone_weights: [1.0, 0.0, 0.0, 0.0] },
        ];
        let indices = (0..vertices.len() as u32).collect();
        Mesh::<AnimatedVertex> {vertices, indices}
    };

    let mut position = Vec3 { x: 0.0, y: 0.0, z: -10.0 };
    let mut cam_yaw = 0.0;
    let mut cam_pitch = 0.0;

    let proj_mat = perspective_matrix(TAU / 4.0, 0.1, 10000.0);
    let inv_proj_mat = inverse_perspective_matrix(TAU / 4.0, 0.1, 10000.0);

    let mut event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("99-game")
        .with_inner_size(winit::dpi::LogicalSize::new(f64::from(window_width), f64::from(window_height)))
        .build(&event_loop)
        .unwrap();
    window.set_cursor_grab(winit::window::CursorGrabMode::Confined).unwrap();
    window.set_cursor_visible(false);

    //# Set up renderer
    let mut renderer = Renderer::<AnimatedVertex>::new(&window, window_width, window_height);

    let shadow_texture = renderer.register_image(RedHotImageCreateInfo {
        //. Create an image to store the shadow map
        size: ImageSize::Fixed(4096, 4096),
        format: vk::Format::D32_SFLOAT,                                                      //. That consists of depth? f32's
        usage: vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT | vk::ImageUsageFlags::SAMPLED, //. Which will be used as a depth stencil, and then as a sampled texture
        memory_flags: vk::MemoryPropertyFlags::DEVICE_LOCAL,                                 //. Which will only be on the GPU
        image_aspect_mask: vk::ImageAspectFlags::DEPTH,
    });
    let shadow_stage = renderer.register_stage(
        "Shadow".to_owned(),
        include_shader!("shadow.vert"),
        include_shader!("shadow.frag"),
        vk::PipelineRasterizationStateCreateInfo {
            cull_mode: vk::CullModeFlags::FRONT,
            front_face: vk::FrontFace::COUNTER_CLOCKWISE,
            line_width: 1.0,
            polygon_mode: vk::PolygonMode::FILL,
            ..Default::default()
        },
        vk::PipelineDepthStencilStateCreateInfo {
            depth_test_enable: 1,
            depth_write_enable: 1,
            depth_compare_op: vk::CompareOp::LESS,
            front: vk::StencilOpState { fail_op: vk::StencilOp::KEEP, pass_op: vk::StencilOp::KEEP, depth_fail_op: vk::StencilOp::KEEP, compare_op: vk::CompareOp::ALWAYS, ..Default::default() },
            back: vk::StencilOpState { fail_op: vk::StencilOp::KEEP, pass_op: vk::StencilOp::KEEP, depth_fail_op: vk::StencilOp::KEEP, compare_op: vk::CompareOp::ALWAYS, ..Default::default() },
            max_depth_bounds: 1.0,
            ..Default::default()
        },
        *vk::PipelineColorBlendStateCreateInfo::builder().attachments(&[]),
        [
            vk::VertexInputAttributeDescription { location: 0, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 0 as u32 },
            vk::VertexInputAttributeDescription { location: 1, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 4 * 32 / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 2, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 8 * 32 / 8 as u32 },
            //
            // vk::VertexInputAttributeDescription { location: 3, binding: 0, format: vk::Format::R8G8B8A8_UINT, offset: 12 * 32 / 8 as u32 }, //. this doesn't work
            vk::VertexInputAttributeDescription { location: 3, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 0 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 4, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 1 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 5, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 2 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 6, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 3 * 8) / 8 as u32 },
            //
            // vk::VertexInputAttributeDescription { location:  7, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: (12 * 32 + 4 * 8) / 8 as u32 }, //. this only works for exactly 4, and then the shader has to specify vec4, instead of float[4]
            vk::VertexInputAttributeDescription { location: 7, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 0 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 8, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 1 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 9, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 2 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 10, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 3 * 32) / 8 as u32 },
        ],
        vec![red_hot::renderer::RedHotStageImage::Image(shadow_texture)],
        &[vk::AttachmentDescription {
            format: vk::Format::D32_SFLOAT,
            samples: vk::SampleCountFlags::TYPE_1,
            load_op: vk::AttachmentLoadOp::CLEAR,
            store_op: vk::AttachmentStoreOp::STORE,
            initial_layout: vk::ImageLayout::UNDEFINED,
            final_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            ..Default::default()
        }],
        [vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } }],
        &[(*vk::SubpassDescription::builder()
            .depth_stencil_attachment(&vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL })
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS))],
        &[vk::SubpassDependency {
            src_subpass: 0,
            dst_subpass: vk::SUBPASS_EXTERNAL,
            src_stage_mask: vk::PipelineStageFlags::LATE_FRAGMENT_TESTS,
            src_access_mask: vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
            dst_stage_mask: vk::PipelineStageFlags::FRAGMENT_SHADER,
            dst_access_mask: vk::AccessFlags::SHADER_READ,
            ..Default::default()
        }],
        &[],
    );

    let shadow_texture2 = renderer.register_image(RedHotImageCreateInfo {
        //. Create an image to store the shadow map
        size: ImageSize::Fixed(4096, 4096),
        format: vk::Format::D32_SFLOAT,                                                      //. That consists of depth? f32's
        usage: vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT | vk::ImageUsageFlags::SAMPLED, //. Which will be used as a depth stencil, and then as a sampled texture
        memory_flags: vk::MemoryPropertyFlags::DEVICE_LOCAL,                                 //. Which will only be on the GPU
        image_aspect_mask: vk::ImageAspectFlags::DEPTH,
    });
    let shadow_stage2 = renderer.register_stage(
        "Shadow".to_owned(),
        include_shader!("shadow.vert"),
        include_shader!("shadow.frag"),
        vk::PipelineRasterizationStateCreateInfo {
            cull_mode: vk::CullModeFlags::FRONT,
            front_face: vk::FrontFace::COUNTER_CLOCKWISE,
            line_width: 1.0,
            polygon_mode: vk::PolygonMode::FILL,
            ..Default::default()
        },
        vk::PipelineDepthStencilStateCreateInfo {
            depth_test_enable: 1,
            depth_write_enable: 1,
            depth_compare_op: vk::CompareOp::LESS,
            front: vk::StencilOpState { fail_op: vk::StencilOp::KEEP, pass_op: vk::StencilOp::KEEP, depth_fail_op: vk::StencilOp::KEEP, compare_op: vk::CompareOp::ALWAYS, ..Default::default() },
            back: vk::StencilOpState { fail_op: vk::StencilOp::KEEP, pass_op: vk::StencilOp::KEEP, depth_fail_op: vk::StencilOp::KEEP, compare_op: vk::CompareOp::ALWAYS, ..Default::default() },
            max_depth_bounds: 1.0,
            ..Default::default()
        },
        *vk::PipelineColorBlendStateCreateInfo::builder().attachments(&[]),
        [
            vk::VertexInputAttributeDescription { location: 0, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 0 as u32 },
            vk::VertexInputAttributeDescription { location: 1, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 4 * 32 / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 2, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 8 * 32 / 8 as u32 },
            //
            // vk::VertexInputAttributeDescription { location: 3, binding: 0, format: vk::Format::R8G8B8A8_UINT, offset: 12 * 32 / 8 as u32 }, //. this doesn't work
            vk::VertexInputAttributeDescription { location: 3, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 0 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 4, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 1 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 5, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 2 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 6, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 3 * 8) / 8 as u32 },
            //
            // vk::VertexInputAttributeDescription { location:  7, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: (12 * 32 + 4 * 8) / 8 as u32 }, //. this only works for exactly 4, and then the shader has to specify vec4, instead of float[4]
            vk::VertexInputAttributeDescription { location: 7, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 0 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 8, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 1 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 9, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 2 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 10, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 3 * 32) / 8 as u32 },
        ],
        vec![red_hot::renderer::RedHotStageImage::Image(shadow_texture2)],
        &[vk::AttachmentDescription {
            format: vk::Format::D32_SFLOAT,
            samples: vk::SampleCountFlags::TYPE_1,
            load_op: vk::AttachmentLoadOp::CLEAR,
            store_op: vk::AttachmentStoreOp::STORE,
            initial_layout: vk::ImageLayout::UNDEFINED,
            final_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            ..Default::default()
        }],
        [vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } }],
        &[(*vk::SubpassDescription::builder()
            .depth_stencil_attachment(&vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL })
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS))],
        &[vk::SubpassDependency {
            src_subpass: 0,
            dst_subpass: vk::SUBPASS_EXTERNAL,
            src_stage_mask: vk::PipelineStageFlags::LATE_FRAGMENT_TESTS,
            src_access_mask: vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
            dst_stage_mask: vk::PipelineStageFlags::FRAGMENT_SHADER,
            dst_access_mask: vk::AccessFlags::SHADER_READ,
            ..Default::default()
        }],
        &[],
    );

    let depth_image = renderer.register_image(RedHotImageCreateInfo {
        size: ImageSize::SurfaceSize,
        format: vk::Format::D32_SFLOAT,
        usage: vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
        memory_flags: vk::MemoryPropertyFlags::DEVICE_LOCAL,
        image_aspect_mask: vk::ImageAspectFlags::DEPTH,
    });

    #[rustfmt::skip]
    let default_stage = renderer.register_stage(
        "Default".to_owned(),
        include_shader!("main.vert"),
        include_shader!("main.frag"),
        vk::PipelineRasterizationStateCreateInfo {
            cull_mode: vk::CullModeFlags::BACK,
            front_face: vk::FrontFace::COUNTER_CLOCKWISE,
            line_width: 1.0,
            polygon_mode: vk::PolygonMode::FILL,
            ..Default::default()
        },
        vk::PipelineDepthStencilStateCreateInfo {
            depth_test_enable: 1,
            depth_write_enable: 1,
            depth_compare_op: vk::CompareOp::LESS,
            front: vk::StencilOpState { fail_op: vk::StencilOp::KEEP, pass_op: vk::StencilOp::KEEP, depth_fail_op: vk::StencilOp::KEEP, compare_op: vk::CompareOp::ALWAYS, ..Default::default() },
            back: vk::StencilOpState { fail_op: vk::StencilOp::KEEP, pass_op: vk::StencilOp::KEEP, depth_fail_op: vk::StencilOp::KEEP, compare_op: vk::CompareOp::ALWAYS, ..Default::default() },
            max_depth_bounds: 1.0,
            ..Default::default()
        },
        *vk::PipelineColorBlendStateCreateInfo::builder().logic_op(vk::LogicOp::CLEAR).attachments(&[vk::PipelineColorBlendAttachmentState {
            blend_enable: 0,
            src_color_blend_factor: vk::BlendFactor::SRC_COLOR,
            dst_color_blend_factor: vk::BlendFactor::ONE_MINUS_DST_COLOR,
            color_blend_op: vk::BlendOp::ADD,
            src_alpha_blend_factor: vk::BlendFactor::ZERO,
            dst_alpha_blend_factor: vk::BlendFactor::ZERO,
            alpha_blend_op: vk::BlendOp::ADD,
            color_write_mask: vk::ColorComponentFlags::RGBA,
        }]),
        [
            vk::VertexInputAttributeDescription { location: 0, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 0 as u32 },
            vk::VertexInputAttributeDescription { location: 1, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 4 * 32 / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 2, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 8 * 32 / 8 as u32 },
            //
            // vk::VertexInputAttributeDescription { location: 3, binding: 0, format: vk::Format::R8G8B8A8_UINT, offset: 12 * 32 / 8 as u32 }, //. this doesn't work
            vk::VertexInputAttributeDescription { location: 3, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 0 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 4, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 1 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 5, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 2 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 6, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 3 * 8) / 8 as u32 },
            //
            // vk::VertexInputAttributeDescription { location:  7, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: (12 * 32 + 4 * 8) / 8 as u32 }, //. this only works for exactly 4, and then the shader has to specify vec4, instead of float[4]
            vk::VertexInputAttributeDescription { location:  7, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 0 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location:  8, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 1 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location:  9, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 2 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 10, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 3 * 32) / 8 as u32 },
        ],
        vec![red_hot::renderer::RedHotStageImage::SwapchainImage(), red_hot::renderer::RedHotStageImage::Image(depth_image)],
        &[
            vk::AttachmentDescription {
                format: renderer.swapchain_image_format,
                samples: vk::SampleCountFlags::TYPE_1,
                load_op: vk::AttachmentLoadOp::CLEAR,
                store_op: vk::AttachmentStoreOp::STORE,
                final_layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                ..Default::default()
            },
            vk::AttachmentDescription {
                format: vk::Format::D32_SFLOAT,
                samples: vk::SampleCountFlags::TYPE_1,
                load_op: vk::AttachmentLoadOp::CLEAR,
                final_layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                ..Default::default()
            },
        ],
        [
            vk::ClearValue { color: vk::ClearColorValue { float32: [0.05, 0.01, 0.02, 1.0] } }, //. was renderer.clear_color
            vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } },
        ],
        &[*vk::SubpassDescription::builder()
            .color_attachments(&[vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL }])
            .depth_stencil_attachment(&vk::AttachmentReference { attachment: 1, layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL })
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)],
        &[vk::SubpassDependency {
            src_subpass: vk::SUBPASS_EXTERNAL,
            src_stage_mask: vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            dst_access_mask: vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            dst_stage_mask: vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            ..Default::default()
        }],
        &[
            (
                &red_hot::renderer::RedHotStageImage::Image(shadow_texture),
                *vk::SamplerCreateInfo::builder()
                    .compare_enable(true)
                    .compare_op(vk::CompareOp::LESS_OR_EQUAL)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
            ),
            (
                &red_hot::renderer::RedHotStageImage::Image(shadow_texture2),
                *vk::SamplerCreateInfo::builder()
                    .compare_enable(true)
                    .compare_op(vk::CompareOp::LESS_OR_EQUAL)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
            ),
        ],
    );

    let debug_stage = renderer.register_stage(
        "Debug_Meshes".to_owned(),
        include_shader!("main.vert"),
        include_shader!("green.frag"),
        vk::PipelineRasterizationStateCreateInfo { cull_mode: vk::CullModeFlags::NONE, line_width: 1.0, polygon_mode: vk::PolygonMode::LINE, ..Default::default() },
        vk::PipelineDepthStencilStateCreateInfo {
            depth_test_enable: 1,
            depth_write_enable: 1,
            depth_compare_op: vk::CompareOp::LESS,
            front: vk::StencilOpState { fail_op: vk::StencilOp::KEEP, pass_op: vk::StencilOp::KEEP, depth_fail_op: vk::StencilOp::KEEP, compare_op: vk::CompareOp::ALWAYS, ..Default::default() },
            back: vk::StencilOpState { fail_op: vk::StencilOp::KEEP, pass_op: vk::StencilOp::KEEP, depth_fail_op: vk::StencilOp::KEEP, compare_op: vk::CompareOp::ALWAYS, ..Default::default() },
            max_depth_bounds: 1.0,
            ..Default::default()
        },
        *vk::PipelineColorBlendStateCreateInfo::builder().logic_op(vk::LogicOp::CLEAR).attachments(&[vk::PipelineColorBlendAttachmentState {
            blend_enable: 0,
            src_color_blend_factor: vk::BlendFactor::SRC_COLOR,
            dst_color_blend_factor: vk::BlendFactor::ONE_MINUS_DST_COLOR,
            color_blend_op: vk::BlendOp::ADD,
            src_alpha_blend_factor: vk::BlendFactor::ZERO,
            dst_alpha_blend_factor: vk::BlendFactor::ZERO,
            alpha_blend_op: vk::BlendOp::ADD,
            color_write_mask: vk::ColorComponentFlags::RGBA,
        }]),
        [
            vk::VertexInputAttributeDescription { location: 0, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 0 as u32 },
            vk::VertexInputAttributeDescription { location: 1, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 4 * 32 / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 2, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 8 * 32 / 8 as u32 },
            //
            // vk::VertexInputAttributeDescription { location: 3, binding: 0, format: vk::Format::R8G8B8A8_UINT, offset: 12 * 32 / 8 as u32 }, //. this doesn't work
            vk::VertexInputAttributeDescription { location: 3, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 0 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 4, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 1 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 5, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 2 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 6, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 3 * 8) / 8 as u32 },
            //
            // vk::VertexInputAttributeDescription { location:  7, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: (12 * 32 + 4 * 8) / 8 as u32 }, //. this only works for exactly 4, and then the shader has to specify vec4, instead of float[4]
            vk::VertexInputAttributeDescription { location: 7, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 0 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 8, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 1 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 9, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 2 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 10, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 3 * 32) / 8 as u32 },
        ],
        vec![red_hot::renderer::RedHotStageImage::SwapchainImage(), red_hot::renderer::RedHotStageImage::Image(depth_image)],
        &[
            vk::AttachmentDescription {
                format: renderer.swapchain_image_format,
                samples: vk::SampleCountFlags::TYPE_1,
                load_op: vk::AttachmentLoadOp::LOAD,
                initial_layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                store_op: vk::AttachmentStoreOp::STORE,
                final_layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                ..Default::default()
            },
            vk::AttachmentDescription {
                format: vk::Format::D32_SFLOAT,
                samples: vk::SampleCountFlags::TYPE_1,
                load_op: vk::AttachmentLoadOp::CLEAR,
                // initial_layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL, // TODO: non-undefined initial layout is currently unsupported, as I do not create the barriers to transition them into the correct state before the renderpass begins. In this case it is fine too, as we clear it anyways
                final_layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                ..Default::default()
            },
        ],
        [
            vk::ClearValue { color: vk::ClearColorValue { float32: [1.0, 0.0, 0.0, 0.0] } },
            vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } },
        ],
        &[*vk::SubpassDescription::builder()
            .color_attachments(&[vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL }])
            .depth_stencil_attachment(&vk::AttachmentReference { attachment: 1, layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL })
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)],
        &[vk::SubpassDependency {
            src_subpass: vk::SUBPASS_EXTERNAL,
            src_stage_mask: vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            dst_access_mask: vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            dst_stage_mask: vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            ..Default::default()
        }],
        &[],
    );

    let texture_atlas_file: &mut [u8] = &mut read(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/text.bmp")).unwrap();
    let texture_atlas_bmp = parse_bmp(texture_atlas_file);

    let mut texture_atlas_rgba = Vec::with_capacity(texture_atlas_bmp.data.len() / 3 * 4);

    for i in (0..texture_atlas_bmp.data.len()).step_by(3) {
        texture_atlas_rgba.extend_from_slice(&[
            texture_atlas_bmp.data[i + 0],
            texture_atlas_bmp.data[i + 1],
            texture_atlas_bmp.data[i + 2],
            if texture_atlas_bmp.data[i + 0] == texture_atlas_bmp.data[i + 1] && texture_atlas_bmp.data[i + 1] == texture_atlas_bmp.data[i + 2] {
                255 - texture_atlas_bmp.data[i + 0] //. Grey = transparent
            } else {
                255
            },
        ]);
    }

    let texture_atlas = renderer.register_image(RedHotImageCreateInfo {
        size: ImageSize::Fixed(texture_atlas_bmp.width, texture_atlas_bmp.height),
        format: vk::Format::R8G8B8A8_UNORM,
        usage: vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        memory_flags: vk::MemoryPropertyFlags::DEVICE_LOCAL,
        image_aspect_mask: vk::ImageAspectFlags::COLOR,
    });

    println!("texture_atlas_bmp.data.len(): {}", texture_atlas_bmp.data.len());
    renderer.write_to_image(red_hot::renderer::RedHotStageImage::Image(texture_atlas), &texture_atlas_rgba);

    let ui_stage = renderer.register_stage(
        "UI".to_owned(),
        include_shader!("ui.vert"),
        include_shader!("ui.frag"),
        vk::PipelineRasterizationStateCreateInfo { cull_mode: vk::CullModeFlags::NONE, line_width: 1.0, polygon_mode: vk::PolygonMode::FILL, ..Default::default() },
        vk::PipelineDepthStencilStateCreateInfo {
            depth_test_enable: 0,
            depth_write_enable: 0,
            front: vk::StencilOpState { fail_op: vk::StencilOp::KEEP, pass_op: vk::StencilOp::KEEP, depth_fail_op: vk::StencilOp::KEEP, compare_op: vk::CompareOp::ALWAYS, ..Default::default() },
            back: vk::StencilOpState { fail_op: vk::StencilOp::KEEP, pass_op: vk::StencilOp::KEEP, depth_fail_op: vk::StencilOp::KEEP, compare_op: vk::CompareOp::ALWAYS, ..Default::default() },
            max_depth_bounds: 1.0,
            ..Default::default()
        },
        *vk::PipelineColorBlendStateCreateInfo::builder().logic_op(vk::LogicOp::CLEAR).attachments(&[vk::PipelineColorBlendAttachmentState {
            blend_enable: 1,
            src_color_blend_factor: vk::BlendFactor::SRC_ALPHA,
            dst_color_blend_factor: vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
            color_blend_op: vk::BlendOp::ADD,
            src_alpha_blend_factor: vk::BlendFactor::ONE,
            dst_alpha_blend_factor: vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
            alpha_blend_op: vk::BlendOp::ADD,
            color_write_mask: vk::ColorComponentFlags::RGBA,
        }]),
        [
            vk::VertexInputAttributeDescription { location: 0, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 0 as u32 },
            vk::VertexInputAttributeDescription { location: 1, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 4 * 32 / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 2, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 8 * 32 / 8 as u32 },
            //
            // vk::VertexInputAttributeDescription { location: 3, binding: 0, format: vk::Format::R8G8B8A8_UINT, offset: 12 * 32 / 8 as u32 }, //. this doesn't work
            vk::VertexInputAttributeDescription { location: 3, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 0 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 4, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 1 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 5, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 2 * 8) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 6, binding: 0, format: vk::Format::R8_UINT, offset: (12 * 32 + 3 * 8) / 8 as u32 },
            //
            // vk::VertexInputAttributeDescription { location:  7, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: (12 * 32 + 4 * 8) / 8 as u32 }, //. this only works for exactly 4, and then the shader has to specify vec4, instead of float[4]
            vk::VertexInputAttributeDescription { location: 7, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 0 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 8, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 1 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 9, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 2 * 32) / 8 as u32 },
            vk::VertexInputAttributeDescription { location: 10, binding: 0, format: vk::Format::R32_SFLOAT, offset: (12 * 32 + 4 * 8 + 3 * 32) / 8 as u32 },
        ],
        vec![red_hot::renderer::RedHotStageImage::SwapchainImage()],
        &[vk::AttachmentDescription {
            format: renderer.swapchain_image_format,
            samples: vk::SampleCountFlags::TYPE_1,
            load_op: vk::AttachmentLoadOp::LOAD,
            initial_layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            store_op: vk::AttachmentStoreOp::STORE,
            final_layout: vk::ImageLayout::PRESENT_SRC_KHR,
            ..Default::default()
        }],
        [vk::ClearValue { color: vk::ClearColorValue { float32: [1.0, 0.0, 0.0, 0.0] } }],
        &[*vk::SubpassDescription::builder()
            .color_attachments(&[vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL }])
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)],
        &[vk::SubpassDependency {
            src_subpass: vk::SUBPASS_EXTERNAL,
            src_stage_mask: vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            dst_access_mask: vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            dst_stage_mask: vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            ..Default::default()
        }],
        &[(
            &red_hot::renderer::RedHotStageImage::Image(texture_atlas),
            *vk::SamplerCreateInfo::builder()
                .compare_enable(false)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
        )],
    );

    let cube_meshi = renderer.register_mesh(cube_mesh);
    // TODO[api]: Ideally the renderer is switched to not be generic over the vertex type and instead associates those to each stage, as the stages now define their own VertexAttributeDescriptions. This would allow us to not use AnimatedVertex with bones and weights for non-animated meshes like this.
    let plane_meshi = renderer.register_mesh(plane_mesh);
    let inverse_cube_meshi = renderer.register_mesh(inverse_cube_mesh);
    let room_box = Object { transform: Transform { position: [0.0, -100.0, 0.0].into(), scale: [100.0, 100.0, 100.0].into(), ..Transform::default() }, meshi: inverse_cube_meshi };

    //# Load assets from files
    struct AssetManager<'a> {
        _backing_data: Vec<Vec<u8>>,
        parsed_views: HashMap<String, (Gltf, &'a [u8])>,
    }

    impl<'a> AssetManager<'a> {
        fn new(filepaths: &[&str]) -> AssetManager<'a> {
            let mut backing_data = Vec::with_capacity(filepaths.len());
            let mut parsed_views = HashMap::with_capacity(filepaths.len());

            for path in filepaths {
                backing_data.push(read(path).unwrap());
                //. Safety: Assumes we NEVER; A) modify the contents of the vec (might realloc), and B) never drop the vec, as this would invalidate the pointer
                let raw_data = backing_data.last_mut().unwrap().as_mut_slice() as *mut [u8];
                let (gltf_header, blob_slice) = glb::parse(unsafe { std::slice::from_raw_parts_mut(raw_data as *mut u8, raw_data.len()) });
                parsed_views.insert(path.to_string(), (gltf_header, &*blob_slice));
                //. Only return immutable slice
            }

            AssetManager { _backing_data: backing_data, parsed_views }
        }
    }

    let glb_file_paths = [
        concat!(env!("CARGO_MANIFEST_DIR"), "/assets/Glorp.glb"),
        concat!(env!("CARGO_MANIFEST_DIR"), "/assets/test.glb"),
        concat!(env!("CARGO_MANIFEST_DIR"), "/assets/fox.glb"),
    ];
    let asset_man = AssetManager::new(&glb_file_paths);

    //# Game?
    let mut rng = rand::rngs::StdRng::seed_from_u64(69);
    const WORM_COUNT: u32 = 10;
    let mut animated_objects: Vec<AnimatedObject> = Vec::with_capacity(WORM_COUNT as usize + 2);
    let mut random_walks: Vec<(usize, RandomWalk)> = Vec::new(); //. Index into animated_objects, RandomWalk struct to store state

    let (glorp_gltf_header, glorp_gltf_buffer) = asset_man.parsed_views.get(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/Glorp.glb")).unwrap();
    let glorp_meshi = renderer.register_mesh(animated_vertex_mesh_from_gltf_data((&glorp_gltf_header, glorp_gltf_buffer))); // TODO: Add these to content management system mayhaps
    let glorp_animations = animations_from_gltf_data(&glorp_gltf_header, glorp_gltf_buffer); // TODO: Add these to content management system mayhaps

    let player = AnimatedObject {
        object: Object {
            transform: Transform { position: Vec3::<f32> { x: 0.0, y: -10.5, z: 30.0 }, rotation: Quaternion::from_axis_rotation(Vec3 { x: 1.0, y: 0.0, z: 0.0 }.normalize(), PI), scale: Vec3::one() },
            meshi: glorp_meshi,
        },
        animation_handler: AnimationHandler {
            animations: &glorp_animations,
            current_animation: glorp_animations.len() as u8 - 1,
            current_anim_time: 0.0,
            gltf_header: glorp_gltf_header,
            gltf_buffer: *glorp_gltf_buffer,
        },
    };
    random_walks.push((
        animated_objects.len(),
        RandomWalk::new(PartitionMap::new(Gait { animation: 1, speed: 12.0 }, vec![(0.5, Gait { animation: 2, speed: 24.0 })]), 50.0, &mut rng),
    ));
    animated_objects.push(player);

    let (fox_gltf_header, fox_gltf_buffer) = asset_man.parsed_views.get(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/fox.glb")).unwrap();
    let fox_meshi = renderer.register_mesh(animated_vertex_mesh_from_gltf_data((&fox_gltf_header, fox_gltf_buffer))); // TODO: Add these to content management system mayhaps
    let fox_animations = animations_from_gltf_data(&fox_gltf_header, fox_gltf_buffer); // TODO: Add these to content management system mayhaps

    let fox = AnimatedObject {
        object: Object {
            transform: Transform {
                position: Vec3::<f32> { x: 0.0, y: 0.5, z: 30.0 },
                rotation: Quaternion::from_axis_rotation(Vec3 { x: 1.0, y: 0.0, z: 0.0 }.normalize(), PI),
                scale: Vec3::one() * 0.1,
            },
            meshi: fox_meshi,
        },
        animation_handler: AnimationHandler {
            animations: &fox_animations,
            current_animation: fox_animations.len() as u8 - 1,
            current_anim_time: 0.0,
            gltf_header: fox_gltf_header,
            gltf_buffer: *fox_gltf_buffer,
        },
    };

    random_walks.push((
        animated_objects.len(),
        RandomWalk::new(PartitionMap::new(Gait { animation: 3, speed: 12.0 }, vec![(0.5, Gait { animation: 1, speed: 24.0 })]), 50.0, &mut rng),
    ));
    animated_objects.push(fox);

    let (worm_gltf_header, worm_gltf_buffer) = asset_man.parsed_views.get(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/test.glb")).unwrap();
    let worm_meshi = renderer.register_mesh(animated_vertex_mesh_from_gltf_data((&worm_gltf_header, worm_gltf_buffer)));
    let worm_animations = animations_from_gltf_data(&worm_gltf_header, worm_gltf_buffer);
    for _i in 0..WORM_COUNT {
        random_walks.push((
            animated_objects.len(),
            RandomWalk::new(PartitionMap::new(Gait { animation: 0, speed: 0.0 }, vec![(0.9, Gait { animation: 1, speed: 24.0 })]), 50.0, &mut rng),
        ));
        animated_objects.push(AnimatedObject {
            object: Object {
                transform: Transform {
                    position: Vec3::<f32> { x: rng.random_range(-50.0..50.0), y: 0.0, z: 30.0 + rng.random_range(-50.0..50.0) },
                    rotation: Quaternion::from_axis_rotation(Vec3 { x: 1.0, y: 0.0, z: 0.0 }.normalize(), PI),
                    scale: Vec3::one(),
                },
                meshi: worm_meshi,
            },
            animation_handler: AnimationHandler {
                animations: &worm_animations,
                current_animation: worm_animations.len() as u8 - 1,
                current_anim_time: rng.random_range(0.0..1.0),
                gltf_header: worm_gltf_header,
                gltf_buffer: *worm_gltf_buffer,
            },
        });
    }

    let mut light_box = Object { transform: Transform::default(), meshi: cube_meshi };
    let mut light_box2 = Object { transform: Transform::default(), meshi: cube_meshi };

    let mut last_time;
    let mut current_time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let mut t = 0.0;
    let mut dt = 0.01;
    let mut control = 1.0;
    let mut should_close = false;
    let light_proj_matrix = perspective_matrix(TAU / 4.0, 0.1, 400.0);
    let cursor_speed = 0.003;
    let mut cursor = (0.0, 0.0);
    let mut dragging = false;

    let mut typing = false;
    let mut text_input = String::new();
    let mut debug_line = "*loading...".to_owned();
    let text_scale = 0.02;

    let mut focused = false;

    let mut wireframe = false;

    const N_FRAMETIME: usize = 120;
    let mut frametime_circ_buffer = [0.0; N_FRAMETIME];
    let mut frametime_index = 0;

    while !should_close {
        //# Systems
        animation_time_system(&mut animated_objects, dt * control);
        random_walk_system(&mut random_walks, &mut animated_objects, &mut rng, dt);
        light_box.transform.position = Vec3 { x: 50.0 * f32::sin(t), y: -30.0, z: 50.0 * f32::cos(t) };
        light_box.transform.rotation = Quaternion::from_axis_rotation(Vec3 { x: 1.0, y: 1.0, z: 0.0 }.normalize(), 0.01 * dt) * light_box.transform.rotation;
        light_box2.transform.position = Vec3 { x: 50.0 * f32::sin(PI + t), y: -30.0, z: 50.0 * f32::cos(PI + t) };
        light_box2.transform.rotation = Quaternion::from_axis_rotation(Vec3 { x: 1.0, y: 0.0, z: 1.0 }.normalize(), -0.1 * dt) * light_box2.transform.rotation;

        let light_dir = Vec3::forward().rotate(light_box.transform.rotation);
        let light_dir2 = Vec3::forward().rotate(light_box2.transform.rotation);

        cam_pitch = f32::clamp(cam_pitch % TAU, -TAU / 4.0, TAU / 4.0);
        cam_yaw = cam_yaw % TAU;
        let camera_transform = Transform {
            position,
            rotation: Quaternion::from_axis_rotation(Vec3 { x: 0.0, y: 1.0, z: 0.0 }.normalize(), cam_yaw) * Quaternion::from_axis_rotation(Vec3 { x: -1.0, y: 0.0, z: 0.0 }.normalize(), cam_pitch),
            scale: Vec3::one(),
        };

        let ray_dir = screen_to_nearplane_offset(cursor, &camera_transform, &inv_proj_mat) * 2.1; //? 2.1 has is a magic number, related to the size, to make sure all verts are in front of the near-plane

        event_loop.run_return(|event, _, control_flow| {
            *control_flow = ControlFlow::Poll;
            match event {
                Event::WindowEvent {
                    event: WindowEvent::CloseRequested | WindowEvent::KeyboardInput { input: KeyboardInput { state: ElementState::Pressed, virtual_keycode: Some(VirtualKeyCode::Escape), .. }, .. },
                    ..
                } => {
                    should_close = true; //. if we pressed close, close
                    *control_flow = ControlFlow::Exit;
                },
                Event::WindowEvent { event: WindowEvent::ReceivedCharacter(text), .. } => {
                    if typing && !text.is_control() {
                        text_input.push(text);
                    }
                },
                Event::WindowEvent { event: WindowEvent::KeyboardInput { input: KeyboardInput { state: ElementState::Pressed, virtual_keycode: Some(keycode), .. }, .. }, .. } => {
                    if keycode == VirtualKeyCode::Return {
                        //. Handle enter in either case
                        typing = !typing;
                    } else if typing {
                        if keycode == VirtualKeyCode::Back {
                            if !text_input.is_empty() {
                                text_input.pop();
                            }
                        }
                    } else {
                        match keycode {
                            VirtualKeyCode::W => position += Vec3::<f32>::forward().rotate(camera_transform.rotation),
                            VirtualKeyCode::S => position += Vec3::<f32>::backwards().rotate(camera_transform.rotation),
                            VirtualKeyCode::A => position += Vec3::<f32>::left().rotate(camera_transform.rotation),
                            VirtualKeyCode::D => position += Vec3::<f32>::right().rotate(camera_transform.rotation),
                            VirtualKeyCode::Space => position += Vec3::<f32>::up(),
                            VirtualKeyCode::LControl => position += Vec3::<f32>::down(),
                            VirtualKeyCode::R => cam_pitch -= 0.3,
                            VirtualKeyCode::F => cam_pitch += 0.3,
                            VirtualKeyCode::Q => cam_yaw -= 0.3,
                            VirtualKeyCode::E => cam_yaw += 0.3,
                            VirtualKeyCode::Key1 => control -= 0.3,
                            VirtualKeyCode::Key2 => control += 0.3,
                            VirtualKeyCode::H => {},
                            VirtualKeyCode::L => {},
                            // VirtualKeyCode::J => {
                            //     let current_anim = animated_objects[fox_i].animation_handler.current_animation;
                            //     let anims_count = animated_objects[fox_i].animation_handler.animations.len() as u8;
                            //     let next_anim = current_anim.wrapping_add(1) % anims_count;
                            //     animated_objects[fox_i].animation_handler.current_animation = next_anim;
                            //     let anim_name = &animated_objects[fox_i].animation_handler.animations[next_anim as usize].name;
                            //     println!("Setting animation for obj: {fox_i} to ({next_anim}), {anim_name}");
                            // },
                            // VirtualKeyCode::K => {
                            //     let current_anim = animated_objects[fox_i].animation_handler.current_animation;
                            //     let anims_count = animated_objects[fox_i].animation_handler.animations.len() as u8;
                            //     let next_anim = current_anim.wrapping_add(anims_count.wrapping_sub(1)) % anims_count;
                            //     animated_objects[fox_i].animation_handler.current_animation = next_anim;
                            //     let anim_name = &animated_objects[fox_i].animation_handler.animations[next_anim as usize].name;
                            //     println!("Setting animation for obj: {fox_i} to ({next_anim}), {anim_name}");
                            // },
                            VirtualKeyCode::Z => wireframe = !wireframe,
                            _ => (),
                        }
                    }
                },
                Event::WindowEvent { event: WindowEvent::MouseInput { button: MouseButton::Middle, state, .. }, .. } => match state {
                    ElementState::Pressed => dragging = true,
                    ElementState::Released => dragging = false,
                },
                Event::DeviceEvent { event: DeviceEvent::MouseMotion { delta: (mouse_x, mouse_y) }, .. } => {
                    if focused && dragging {
                        cam_yaw += mouse_x as f32 / 40.0;
                        cam_pitch += mouse_y as f32 / 40.0;
                    }
                    let (x, y) = cursor;
                    cursor = (f32::clamp(x + (mouse_x as f32) * cursor_speed, -1.0, 1.0), f32::clamp(y + (mouse_y as f32) * cursor_speed, -1.0, 1.0));
                },
                Event::WindowEvent { event: WindowEvent::Resized(_physical_size), .. } => {
                    let size = window.inner_size();
                    if window_width != size.width || window_height != size.height {
                        window_width = size.width;
                        window_height = size.height;
                        // BUG: On GLaDOS (Debian KDE Wayland) windows get moved instead of resized, and the size is incomprehensible?!?!
                        renderer.resize_window(window_width, window_height);
                    }
                },
                Event::WindowEvent { event: WindowEvent::Focused(focus), .. } => {
                    focused = focus;
                    window.set_cursor_visible(!focus);
                },
                Event::MainEventsCleared => {
                    //# (Re-)Animate the bones (Necromancers be like)
                    let skeletons: Vec<_> = animated_objects
                        .iter()
                        .map(|AnimatedObject { object: _, animation_handler }| {
                            let current_anim = animation_handler.current_animation as usize;
                            let current_time = animation_handler.current_anim_time;
                            animated_skeleton(animation_handler.gltf_header, animation_handler.gltf_buffer, &animation_handler.animations[current_anim], current_time)
                        })
                        .collect();

                    //# Render the objects
                    renderer.render_begin(DrawUniform { _dummy: 0.0 });
                    renderer.render_stage(
                        shadow_stage,
                        ShadowStageUniform { view_mat: light_box.transform.get_inverse_matrix(), proj_mat: light_proj_matrix },
                        animated_objects.iter().map(|x| x.object.meshi).collect(),
                        animated_objects
                            .iter()
                            .enumerate()
                            .map(|(i, AnimatedObject { object, animation_handler: _ })| AnimatedObjectUniform { model_mat: object.transform.get_matrix(), skeleton: skeletons[i], is_light: 0 })
                            .collect(),
                    );
                    renderer.render_stage(
                        shadow_stage2,
                        ShadowStageUniform { view_mat: light_box2.transform.get_inverse_matrix(), proj_mat: light_proj_matrix },
                        animated_objects.iter().map(|x| x.object.meshi).collect(),
                        animated_objects
                            .iter()
                            .enumerate()
                            .map(|(i, AnimatedObject { object, animation_handler: _ })| AnimatedObjectUniform { model_mat: object.transform.get_matrix(), skeleton: skeletons[i], is_light: 0 })
                            .collect(),
                    );
                    let render_stage_uniform = RenderStageUniform {
                        view_mat: camera_transform.get_inverse_matrix(),
                        proj_mat,
                        light_view_proj_mat: light_proj_matrix * light_box.transform.get_inverse_matrix(),
                        light_view_proj_mat2: light_proj_matrix * light_box2.transform.get_inverse_matrix(),
                        light_dir: [light_dir.x, light_dir.y, light_dir.z, 0.0],
                        light_dir2: [light_dir2.x, light_dir2.y, light_dir2.z, 0.0],
                    };
                    let static_skeleton = [Mat4x4::<f32>::unit(); SKELETON_SIZE]; //. Non-animated objects (cursor, room, lights) are all skinned to bone 0, which stays the identity
                    renderer.render_stage(
                        default_stage,
                        render_stage_uniform,
                        animated_objects
                            .iter()
                            .map(|AnimatedObject { object, animation_handler: _ }| object.meshi)
                            .chain([cube_meshi, room_box.meshi, light_box.meshi, light_box2.meshi])
                            .collect(),
                        animated_objects
                            .iter()
                            .enumerate()
                            .map(|(i, AnimatedObject { object, animation_handler: _ })| AnimatedObjectUniform { model_mat: object.transform.get_matrix(), skeleton: skeletons[i], is_light: 0 })
                            .chain([
                                AnimatedObjectUniform {
                                    model_mat: Transform { position: (camera_transform.position + ray_dir), rotation: Quaternion::<f32>::identity(), scale: Vec3::one() * 0.001 }.get_matrix(),
                                    skeleton: static_skeleton,
                                    is_light: 0,
                                },
                                AnimatedObjectUniform { model_mat: room_box.transform.get_matrix(), skeleton: static_skeleton, is_light: 0 },
                                AnimatedObjectUniform { model_mat: light_box.transform.get_matrix(), skeleton: static_skeleton, is_light: 1 },
                                AnimatedObjectUniform { model_mat: light_box2.transform.get_matrix(), skeleton: static_skeleton, is_light: 1 },
                            ])
                            .collect(),
                    );
                    // TODO[api]: As it stands now, I can't legally toggle the last layer naively. The second last stage has to leave the attachment in COLOR_ATTACHMENT_OPTIMAL for the lats stage, and the last stage then transitions it to PRESENT_SRC_KHR.
                    // TODO[api]: I'd either have to have two versions of previou stages and swap the entire chain of stages so that the last one uses the PRESENT_SRC_KHR version, or add another stage afterwards to transition, or, the correct option, implement a way to setup memory barriers via the renderer and do the transition through there.
                    // TODO[api]: The UI stage now works as "another stage afterwards" solution (which means it can't be toggled, but whatever), which now handles the transision, so we can toggle the debug stage.
                    if wireframe {
                        renderer.render_stage(
                            debug_stage,
                            render_stage_uniform,
                            animated_objects.iter().map(|x| x.object.meshi).collect(),
                            animated_objects
                                .iter()
                                .enumerate()
                                .map(|(i, AnimatedObject { object, animation_handler: _ })| AnimatedObjectUniform { model_mat: object.transform.get_matrix(), skeleton: skeletons[i], is_light: 0 })
                                .collect(),
                        );
                    }

                    //# UI
                    let ui_objects: Vec<UiObjectUniform> = if text_input.is_empty() { "*ENTER*" } else { &text_input }
                        .chars()
                        .enumerate()
                        .map(|(i, char)| {
                            let (atlas_x, atlas_y) = texture_atlas_letter_coords(char);
                            let scale = text_scale;
                            let row_count = (1.0 / scale) as usize;
                            let ratio = window_width as f32 / window_height as f32;

                            UiObjectUniform {
                                model_mat: Transform {
                                    position: Vec3 { x: -1.0 + scale + (i % row_count) as f32 * scale * 2.0, y: -1.0 + scale * ratio + ((i / row_count) as f32 * scale * ratio * 2.0), z: 0.0 },
                                    rotation: Quaternion::from_axis_rotation(Vec3::right(), TAU / 4.0),
                                    scale: Vec3 { x: scale, y: scale, z: scale * ratio },
                                }
                                .get_matrix(),

                                color: Vec3 { x: 0.3, y: 0.2, z: 0.9 },

                                use_color: if "abcdefghijklmnopqrstuvwxyz0123456789+-?=!.:,;' ".contains(char.to_ascii_lowercase()) {
                                    1
                                } else {
                                    0
                                },

                                texture_offset: [
                                    (1.0 + atlas_x as f32 * 99.0) / texture_atlas_bmp.width as f32,
                                    (1.0 + atlas_y as f32 * 98.5) / texture_atlas_bmp.height as f32,
                                ],

                                texture_area: [98.0 / texture_atlas_bmp.width as f32, 98.0 / texture_atlas_bmp.height as f32],
                            }
                        })
                        .chain([{
                            let scale = text_scale;
                            let ratio = window_width as f32 / window_height as f32;
                            UiObjectUniform {
                                model_mat: Transform {
                                    position: Vec3 { x: 1.0 - scale, y: 1.0 - scale * ratio, z: 0.0 },
                                    rotation: Quaternion::from_axis_rotation(Vec3::right(), TAU / 4.0),
                                    scale: Vec3 { x: scale, y: scale, z: scale * ratio },
                                }
                                .get_matrix(),

                                color: Vec3 { x: 0.3, y: 0.2, z: 0.9 },
                                use_color: 0,
                                texture_offset: [
                                    (1.0 + ((t / 0.1) as u32 % 8) as f32 * 99.0) / texture_atlas_bmp.width as f32,
                                    (1.0 + 12 as f32 * 98.75) / texture_atlas_bmp.height as f32,
                                ],

                                texture_area: [98.0 / texture_atlas_bmp.width as f32, 98.0 / texture_atlas_bmp.height as f32],
                            }
                        }])
                        .chain({
                            let scale = text_scale;
                            let ratio = window_width as f32 / window_height as f32;

                            let line_count = debug_line.matches('\n').count() + 1;

                            debug_line
                                .as_str()
                                .split('\n')
                                .enumerate()
                                .flat_map(move |(line_index, line)| line.chars().enumerate().map(move |(col, char)| (col, line_index, char)))
                                .map(move |(col, line_index, char)| {
                                    let (atlas_x, atlas_y) = texture_atlas_letter_coords(char);

                                    UiObjectUniform {
                                        model_mat: Transform {
                                            position: Vec3 { x: -1.0 + scale + col as f32 * scale * 2.0, y: 1.0 - scale * ratio - (line_count - 1 - line_index) as f32 * scale * ratio * 2.0, z: 0.0 },
                                            rotation: Quaternion::from_axis_rotation(Vec3::right(), TAU / 4.0),
                                            scale: Vec3 { x: scale, y: scale, z: scale * ratio },
                                        }
                                        .get_matrix(),

                                        color: Vec3 { x: 0.3, y: 0.2, z: 0.9 },

                                        use_color: if "abcdefghijklmnopqrstuvwxyz0123456789+-?=!.:,;' ".contains(char.to_ascii_lowercase()) {
                                            1
                                        } else {
                                            0
                                        },

                                        texture_offset: [
                                            (1.0 + atlas_x as f32 * 99.0) / texture_atlas_bmp.width as f32,
                                            (1.0 + atlas_y as f32 * 98.5) / texture_atlas_bmp.height as f32,
                                        ],

                                        texture_area: [98.0 / texture_atlas_bmp.width as f32, 98.0 / texture_atlas_bmp.height as f32],
                                    }
                                })
                        })
                        .collect();

                    renderer.render_stage(ui_stage, UiStageUniform { is_typing: typing as u32 }, vec![plane_meshi; ui_objects.len()], ui_objects);
                    renderer.render_commit();
                },
                Event::RedrawEventsCleared => *control_flow = ControlFlow::Exit, //. "return"
                _ => (),                                                         //. ignore other events
            }
        });

        last_time = current_time;
        current_time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        dt = (current_time - last_time).as_secs_f32();
        frametime_circ_buffer[frametime_index] = dt;
        frametime_index = (frametime_index + 1) % N_FRAMETIME;
        if frametime_circ_buffer[N_FRAMETIME - 1] != 0.0 {
            //. Wait untill buffer is filled
            let avg_frametime = frametime_circ_buffer.iter().sum::<f32>() / N_FRAMETIME as f32;
            debug_line = format!("*t:{t:0.2}\n*fps:{:0.2}\n*Z: toggle wireframe", 1.0 / avg_frametime);
        }

        t = t + dt;
    }

    renderer.destroy();
    println!("Done!");
}
