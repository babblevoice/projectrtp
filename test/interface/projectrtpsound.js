

//const npl = require( "nodeplotlib" )
// eslint-disable-next-line no-unused-vars
const npl = { plot: ( /** @type {any} */ a ) => {} }

/*
Note, timing in Node doesn't appear that accurate. This requires more work if
we can measure jitter. The pcap traces show 0.01 mS jitter but we are getting 4mS
when playing in node. For now, leave checking of timing.
*/

const expect = require( "chai" ).expect
const fs = require( "fs" )
const dgram = require( "dgram" )
const prtp = require( "../../index" )
const rtputils = require( "../util/rtp" )

function gensignal( hz, datalength, magnitude ) {

  const y = Buffer.alloc( datalength * 2 )

  for( let i = 0; i < datalength; i ++ ) {
    y.writeInt16LE( Math.sin( i * ( Math.PI * 2 * ( 1 / 8000 ) ) * hz ) * magnitude, i * 2 )
  }

  return y
}

function concatint16arrays( arrays ) {
  const totalLength = arrays.reduce((sum, arr) => sum + arr.length, 0)

  // Step 2: Create a new Int16Array with total length
  const result = new Int16Array(totalLength)

  // Step 3: Copy each Int16Array into the result
  let offset = 0
  for (const arr of arrays) {
    result.set(arr, offset)
    offset += arr.length
  }

  return result
}

/**
 * 
 * @param { Array< number > } inarray
 * @returns { Int16Array }
 */
function pcmutolinear( inarray ) {
  const out = new Int16Array( inarray.length )
  for( let i = 0; i < inarray.length; i++ ) {
    out[ i ] = prtp.projectrtp.codecx.pcmu2linear16( inarray[ i ] )
  }

  return out
}

/**
 * 
 * @param { Array< number > } inarray
 * @returns { Int16Array }
 */
function pcmatolinear( inarray ) {
  const out = new Int16Array( inarray.length )
  for( let i = 0; i < inarray.length; i++ ) {
    out[ i ] = prtp.projectrtp.codecx.pcma2linear16( inarray[ i ] )
  }

  return out
}

/**
 * Limitation of not parsing ccrc.
 * @param { Buffer } packet
 * @return { object }
 */
function parsertppk( packet ) {
  return {
    sn: packet.readUInt16BE( 2 ),
    ts: packet.readUInt32BE( 4 ),
    pt: packet.readUInt8( 1 ) & 0x7f,
    ssrc: packet.readUInt32BE( 8 ),
    payload: new Uint8Array( packet.slice( 12 ) )
  }
}

/**
 * @param { number } samples
 * @returns { Buffer }
 */
function createwavheader( samples = 8000 ) {
  const audioformat = 1 /* 1 for PCM | 3 for IEEE Float | 6 a law | 7 u law | 0xA112 722 | 0xA116 ilbc */
  const fmtchunksize = 16  /* Should be 16 for PCM */
  const numchannel = 1
  const samplerate = 8000
  const bytespersample = 2
  const byterate = samplerate * numchannel * bytespersample
  const samplealignment = numchannel * bytespersample
  const bitdepth = 16

  const wavheader = Buffer.allocUnsafe( 44 )
  wavheader.write( "RIFF", 0 )
  wavheader.writeUInt32LE( ( samples * numchannel * bytespersample ) + 36, 4 )
  wavheader.write( "WAVEfmt ", 8 )
  wavheader.writeInt32LE( fmtchunksize, 16 )
  wavheader.writeUInt16LE( audioformat, 20 )
  wavheader.writeInt16LE( numchannel, 22 )
  wavheader.writeInt32LE( samplerate, 24 )
  wavheader.writeInt32LE( byterate, 28 )
  wavheader.writeInt16LE( samplealignment, 32 )
  wavheader.writeInt16LE( bitdepth, 34 )
  wavheader.write( "data", 36 )
  wavheader.writeUInt32LE( samples * numchannel * bytespersample, 40 )

  return wavheader
}


describe( "rtpsound", function() {
  //describe( "play with soundsoup", function() {

  it( "play file with zero or none exsisting files and check failure", async function() {

    this.timeout( 800 )
    this.slow( 600 )

    let done
    const finished = new Promise( ( r ) => { done = r } )

    const channel = await prtp.projectrtp.openchannel( { "remote": { "address": "127.0.0.1", "port": 20000, "codec": 0 } }, ( d ) => {
      if( "close" === d.action ) done()
    } )

    expect( channel.close ).to.be.an( "function" )
    expect( channel.play ).to.be.an( "function" )

    expect( channel.play( { "files": [] } ) ).to.equal( false )
    expect( channel.play( {} ) ).to.equal( false )
    expect( channel.play( { "files": [ { "wav": "doesntexsist.wav" } ] } ) ).to.equal( false )

    await new Promise( ( resolve ) => { setTimeout( () => resolve(), 200 ) } )
    channel.close()

    await finished

  } )

  it( "play simple soundsoup and check udp data", async function() {
    /* create our RTP/UDP endpoint */
    const server = dgram.createSocket( "udp4" )
    let receviedpkcount = 0
    let receivedcorrectvalue = 0

    /** @type { prtp.channel } */
    let channel

    server.on( "message", function( msg ) {
      /* This is PCMA encoded data from our flat file */
      const pk = parsertppk( msg )
      /* we can also receive silence */
      if( 228 == pk.payload[ 10 ] ) receivedcorrectvalue++
      receviedpkcount++
    } )

    this.timeout( 3000 )
    this.slow( 2000 )

    let done
    const finished = new Promise( ( r ) => { done = r } )

    server.bind()
    server.on( "listening", async function() {

      const ourport = server.address().port

      channel = await prtp.projectrtp.openchannel( { "remote": { "address": "127.0.0.1", "port": ourport, "codec": 0 } }, function( d ) {
        if( "close" === d.action ) done()
      } )

      expect( channel.play( {
        "files": [
          { "wav": "/tmp/flat.wav" }
        ]
      } ) ).to.be.true

    } )

    await new Promise( ( resolve ) => { setTimeout( () => resolve(), 1100 ) } )
    if( channel ) channel.close()
    server.close()

    await finished

    expect( receviedpkcount ).to.be.within( 48, 60 )
    expect( receivedcorrectvalue ).to.be.within( 48, 60 )
  } )

  it( "loop in soundsoup and check udp data", async function() {

    this.timeout( 6000 )
    this.slow( 5000 )

    /* create our RTP/UDP endpoint */
    const server = dgram.createSocket( "udp4" )
    let receviedpkcount = 0
    let correctvalcount = 0
    let done, cleanedup
    const completpromise = new Promise( resolve => done = resolve )
    const cleanedpromise = new Promise( resolve => cleanedup = resolve )

    server.on( "message", function( msg ) {

      /* This is PCMA encoded data from our flat file */
      if( 228 == msg[ 16 ] ) correctvalcount++
      receviedpkcount++
      /*
      flat.wav has 1 S of audio (8000 samples). 160 per packet compressed = 320 PCM.
      200 packets is 64000 samples so this must have looped to work.
      */
      if( 220 < receviedpkcount ) {
        done()
      }
    } )

    server.bind()
    await new Promise( resolve => server.on( "listening", resolve ) )

    const ourport = server.address().port

    const channel = await prtp.projectrtp.openchannel( { "remote": { "address": "127.0.0.1", "port": ourport, "codec": 0 } }, function( d ) {
      if( "close" == d.action ) cleanedup()
    } )

    expect( channel.play( {
      "loop": true,
      "files": [
        { "wav": "/tmp/flat.wav" }
      ]
    } ) ).to.be.true

    await completpromise

    channel.close()
    server.close()

    await cleanedpromise
    expect( correctvalcount ).to.be.above( 210 )
  } )

  /* I have also used this test to play with file codec conversion to check it is working properly */

  it( "loop in soundsoup file and check udp data", function( done ) {

    this.timeout( 6000 )
    this.slow( 5000 )

    /* create our RTP/UDP endpoint */
    const server = dgram.createSocket( "udp4" )
    let receviedpkcount = 0
    let channel

    let receivedpcmu = []
    server.on( "message", function( msg ) {
      receivedpcmu = [ ...receivedpcmu,  ...Array.from( pcmutolinear( rtputils.parsepk( msg ).payload ) ) ]

      /* This is PCMA encoded data from our flat file */
      //expect( msg[ 16 ] ).to.equal( 0x99 )

      receviedpkcount++
      /*
      flat.wav has 1 S of audio (8000 samples). 160 per packet compressed = 320 PCM.
      200 packets is 64000 samples so this must have looped to work.
      */
      if( 220 < receviedpkcount ) {
        channel.close()
      }

    } )

    server.bind()
    server.on( "listening", async function() {

      const ourport = server.address().port

      channel = await prtp.projectrtp.openchannel( { "remote": { "address": "127.0.0.1", "port": ourport, "codec": 0 } }, function( d ) {

        if( "close" === d.action ) {
          server.close()

          npl.plot( [ {
            y: receivedpcmu,
            type: "scatter"
          } ] )


          done()
        }
      } )

      expect( channel.play( {
        "files": [
          { "loop": true, "wav": "/tmp/440sine.wav" }
        ]
      } ) ).to.be.true

    } )
  } )

  it( "loop soup twice in soundsoup file and check udp data", async function() {

    this.timeout( 4000 )
    this.slow( 3000 )

    /* create our RTP/UDP endpoint */
    const server = dgram.createSocket( "udp4" )
    let receviedpkcount = 0
    let receviedgoodcount = 0

    /** @type { prtp.channel } */
    let channel

    let done
    const finished = new Promise( ( r ) => { done = r } )

    server.on( "message", function( msg ) {

      receviedpkcount++

      /* This is PCMA encoded data from our flat file */
      if( 228 == msg[ 17 ] ) receviedgoodcount++
    } )

    server.bind()
    server.on( "listening", async function() {

      const ourport = server.address().port

      channel = await prtp.projectrtp.openchannel( { "remote": { "address": "127.0.0.1", "port": ourport, "codec": 0 } }, function( d ) {
        if( "close" === d.action ) done()
      } )

      expect( channel.play( { "loop": 2, "files": [ { "wav": "/tmp/flat.wav" } ] } ) ).to.be.true

    } )

    await new Promise( ( resolve ) => { setTimeout( () => resolve(), 2200 ) } )
    channel.close()
    server.close()

    await finished
    /*
      8000 samples looped twice. 100 packets (50 packets/S).
    */

    expect( receviedpkcount ).to.above( 90 )
    expect( receviedgoodcount ).to.be.above( 90 )
  } )

  it( "slightly more complex soundsoup file and check udp data", async function() {

    this.timeout( 10000 )
    this.slow( 9500 )

    /* create our RTP/UDP endpoint */
    const server = dgram.createSocket( "udp4" )
    let receviedpkcount = 0

    let enoughpackets
    const enoughpacketspromise = new Promise( resolve => enoughpackets = resolve )

    let done
    const finished = new Promise( ( r ) => { done = r } )

    /* Track the sequence of PCMA values across file transitions.
       flat=228, flat2=223, flat3=220. flat.wav plays twice (loop=2) so
       no value change between loops. The value sequence is:
       228 → 223 → 228 → 220 → (outer loop restart) 228 → 223 → 228 → 220
       So transitions TO: 223, 228, 220, 228, 223, 228, 220 */
    const expectedtransitions = [ 223, 228, 220, 228, 223, 228, 220 ]
    let transindex = 0
    let lastvalue = 0

    // eslint-disable-next-line complexity
    server.on( "message", function( msg ) {

      receviedpkcount++

      const val = msg[ 17 ]
      if( 0 == val ) return

      if( val !== lastvalue && 0 !== lastvalue ) {
        /* value transition — verify against expected order */
        if( transindex < expectedtransitions.length ) {
          expect( val ).to.equal( expectedtransitions[ transindex ] )
          transindex++
        }

        if( transindex >= expectedtransitions.length ) {
          enoughpackets()
        }
      } else if( 0 === lastvalue ) {
        /* first non-zero packet — should be flat.wav */
        expect( val ).to.equal( 228 )
      }

      lastvalue = val
    } )

    server.bind()
    await new Promise( resolve => server.on( "listening", resolve ) )

    const ourport = server.address().port

    const channel = await prtp.projectrtp.openchannel( { "remote": { "address": "127.0.0.1", "port": ourport, "codec": 0 } }, function( d ) {
      if( "close" === d.action ) done()
    } )

    expect( channel.play( { "loop": 2, "files": [
      { "wav": "/tmp/flat.wav", "loop": 2 },
      { "wav": "/tmp/flat2.wav" },
      { "wav": "/tmp/flat.wav" },
      { "wav": "/tmp/flat3.wav", "start": 40, "stop": 100 }, /* should be 4 packets */
    ] } ) ).to.be.true

    await enoughpacketspromise
    channel.close()
    server.close()

    await finished

    /*
      8000 samples looped twice with 3 sections to play. 400 packets (50 packets/S).
    */
    expect( receviedpkcount ).to.be.above( 400 )
  } )

  it( "play uk ringing and check duration", async function() {
    /* create our RTP/UDP endpoint */
    const server = dgram.createSocket( "udp4" )

    /** @type { prtp.channel } */
    let channel

    let receivedpcmu = []
    server.on( "message", function( msg ) {
      receivedpcmu.push( pcmatolinear( rtputils.parsepk( msg ).payload ) )
    } )

    this.timeout( 6000 )
    this.slow( 5000 )

    let done
    const finished = new Promise( ( r ) => { done = r } )

    server.bind()
    await new Promise( resolve => server.on( "listening", resolve ) )

    const ourport = server.address().port

    let starttime = 0, endtime = 0
    let playcount = 0
    channel = await prtp.projectrtp.openchannel( { "remote": { "address": "127.0.0.1", "port": ourport, "codec": 8 } }, function( d ) {
      //console.log(d)
      if( "play" === d.action && "start" == d.event ) {
        playcount++
        if( playcount >= 1 )
          starttime = + new Date()
      }
      if( "play" === d.action && "end" == d.event && "completed" == d.reason ) {
        endtime = + new Date()
        done()
      }
    } )

    const justringing = { "loop": false, "files": [
      { "wav": "/tmp/uksounds.wav", "start": 1000, "stop": 4000 } 
    ] }

    const flatandringing = { "loop": false, "files": [
      { "wav": "/tmp/flat2.wav" },
      { "wav": "/tmp/uksounds.wav", "start": 1000, "stop": 4000 } 
    ] }

    expect( channel.play( justringing ) ).to.be.true
    expect( channel.play( flatandringing ) ).to.be.true

    await finished

    channel.close()
    server.close()

    await new Promise( resolve => setTimeout( resolve, 100 ) )

    const receviedaudio = concatint16arrays( receivedpcmu )

    /* further test - if you want to play the output */
    if( false ) {
      
      console.log( receviedaudio )

      Buffer.from( receviedaudio )

      const filedata = Buffer.concat( [ createwavheader( receviedaudio.length ), Buffer.from( receviedaudio.buffer ) ] )
      await fs.promises.writeFile("/tmp/testout.wav", filedata )
    }

    //console.log( endtime - starttime )
    expect( receviedaudio.length ).to.be.greaterThan( 23000 )
    // The lower bound was 4000 exclusive — the Rust player hits exactly
    // 4000 ms on nominal runs (nothing to allow JS timer jitter above
    // the sample-perfect duration), so accept the boundary. Upper bound
    // unchanged — anything over 4200 would indicate a real scheduling lag.
    expect( endtime - starttime ).to.be.at.least( 4000 )
    expect( endtime - starttime ).to.be.lessThan( 4200 )
    
  } )

  it( "play long 16kHz wav in soundsoup without truncation", async function() {

    /*
    Regression test for truncation of longer 16kHz files in soundsoup.
    The file is a 52.42s 16kHz mono PCM voicemail recording. We place it
    in a soundsoup alongside a short 8kHz file (as happens in production
    when playing a voicemail followed by menu prompts) and verify we
    receive the full duration of both files.
    */

    const longwav = __dirname + "/pcaps/19a10634-b0b3-4e9a-8a59-935d34813685.wav"
    const longwavduration = 52.42  /* seconds, from ffprobe */

    this.timeout( 62000 )
    this.slow( 56000 )

    const server = dgram.createSocket( "udp4" )
    let receviedpkcount = 0

    server.on( "message", function() {
      receviedpkcount++
    } )

    let done
    const finished = new Promise( ( r ) => { done = r } )

    server.bind()
    await new Promise( resolve => server.on( "listening", resolve ) )

    const ourport = server.address().port

    let starttime = 0, endtime = 0
    const channel = await prtp.projectrtp.openchannel( { "remote": { "address": "127.0.0.1", "port": ourport, "codec": 0 } }, function( d ) {
      if( "play" === d.action && "start" == d.event ) {
        starttime = +new Date()
      }
      if( "play" === d.action && "end" == d.event && "completed" == d.reason ) {
        endtime = +new Date()
        done()
      }
    } )

    /* send keepalive RTP to prevent idle timeout */
    const rtppk = Buffer.alloc( 172 )
    rtppk[ 0 ] = 0x80
    rtppk[ 1 ] = 0x00
    let sn = 0
    const keepalive = setInterval( function() {
      rtppk.writeUInt16BE( sn++, 2 )
      rtppk.writeUInt32BE( sn * 160, 4 )
      rtppk.writeUInt32BE( 0x12345678, 8 )
      server.send( rtppk, 0, rtppk.length, channel.local.port, "127.0.0.1" )
    }, 20 )

    expect( channel.play( {
      "files": [
        { "wav": longwav },
        { "wav": "/tmp/flat.wav" }
      ]
    } ) ).to.be.true

    await finished

    clearInterval( keepalive )
    channel.close()
    server.close()

    await new Promise( resolve => setTimeout( resolve, 100 ) )

    const durationms = endtime - starttime

    /* flat.wav is 1S of 8kHz audio = 50 packets */
    const expectedmin = ( longwavduration + 1 ) * 50 * 0.95 /* 5% tolerance */
    expect( receviedpkcount ).to.be.above( expectedmin )
    expect( durationms ).to.be.greaterThan( ( longwavduration + 1 ) * 1000 * 0.95 )
    expect( durationms ).to.be.lessThan( ( longwavduration + 1 ) * 1000 * 1.10 )
  } )

  before( async () => {

    const samples = 8000
    const bytespersample = 2 /* 16 bit audio */
    const wavheader = createwavheader( samples )
    const values = Buffer.alloc( samples * bytespersample )
    for( let i = 0; i < samples; i++ ) {
      values.writeUInt16LE( 300, i * 2 )
    }
    /* Put a marker at the start of the file */
    values.writeUInt16LE( 1000, 50 )

    await fs.promises.writeFile( "/tmp/flat.wav", Buffer.concat( [ wavheader, values ] ) )

    for( let i = 0; i < samples; i++ ) {
      values.writeUInt16LE( 400, i * 2 )
    }

    await fs.promises.writeFile( "/tmp/flat2.wav", Buffer.concat( [ wavheader, values ] ) )

    for( let i = 0; i < samples; i++ ) {
      values.writeUInt16LE( 500, i * 2 )
    }

    await fs.promises.writeFile( "/tmp/flat3.wav", Buffer.concat( [ wavheader, values ] ) )

    const sig = gensignal( 440, 8000, 1000 )
    await fs.promises.writeFile( "/tmp/440sine.wav", Buffer.concat( [ wavheader, sig ] ) )

    const uktones = "/tmp/uksounds.wav"
    prtp.projectrtp.tone.generate( "350+440*0.5:1000", uktones )
    prtp.projectrtp.tone.generate( "400+450*0.5/0/400+450*0.5/0:400/200/400/2000", uktones )
    prtp.projectrtp.tone.generate( "697+1209*0.5/0/697+1336*0.5/0/697+1477*0.5/0/697+1633*0.5/0:400/100", uktones )
    prtp.projectrtp.tone.generate( "770+1209*0.5/0/770+1336*0.5/0/770+1477*0.5/0/770+1633*0.5/0:400/100", uktones )
    prtp.projectrtp.tone.generate( "852+1209*0.5/0/852+1336*0.5/0/852+1477*0.5/0/852+1633*0.5/0:400/100", uktones )
    prtp.projectrtp.tone.generate( "941+1209*0.5/0/941+1336*0.5/0/941+1477*0.5/0/941+1633*0.5/0:400/100", uktones )
    prtp.projectrtp.tone.generate( "440*0.5:1000", uktones )
    prtp.projectrtp.tone.generate( "440/0:375/375", uktones )
    prtp.projectrtp.tone.generate( "440/0:400/350/225/525", uktones )
    prtp.projectrtp.tone.generate( "440/0:125/125", uktones )

  } )

  it( "rapid play replacement stresses aio cancel and reap", async function() {

    /*
    Rapidly replace the player 20 times in quick succession. Each replacement
    triggers setposition (aio_cancel + reap) on the old file and starts reading
    the new file. This exercises the aio lifecycle under pressure:
    - cancel in-flight operations
    - reap cancelled operations (needsreap tracking)
    - start new operations on reused aiocbs
    - destructor cleanup of abandoned files
    */

    this.timeout( 5000 )
    this.slow( 3000 )

    const server = dgram.createSocket( "udp4" )
    let receviedpkcount = 0

    server.on( "message", function() { receviedpkcount++ } )

    let done
    const finished = new Promise( r => { done = r } )

    server.bind()
    await new Promise( resolve => server.on( "listening", resolve ) )

    const ourport = server.address().port
    const channel = await prtp.projectrtp.openchannel( { "remote": { "address": "127.0.0.1", "port": ourport, "codec": 0 } }, function( d ) {
      if( "close" === d.action ) done()
    } )

    /* rapidly replace the player */
    for( let i = 0; i < 20; i++ ) {
      const file = ( 0 == i % 2 ) ? "/tmp/flat.wav" : "/tmp/flat2.wav"
      expect( channel.play( { "files": [ { "wav": file } ] } ) ).to.be.true
      await new Promise( r => setTimeout( r, 30 ) )
    }

    /* let the last file play out */
    await new Promise( r => setTimeout( r, 1200 ) )

    channel.close()
    server.close()

    await finished

    expect( receviedpkcount ).to.be.above( 30 )
  } )

  it( "many short files in soundsoup stresses file transitions", async function() {

    /*
    A soundsoup with many very short plays (using start/stop) forces
    rapid file transitions. Each transition goes through plusone →
    setposition → aio_cancel → reap → new aio_read. With 10 files
    playing ~3 packets each, we get ~10 transitions in quick succession.
    */

    this.timeout( 5000 )
    this.slow( 3000 )

    const server = dgram.createSocket( "udp4" )
    let receviedpkcount = 0

    server.on( "message", function() { receviedpkcount++ } )

    let done
    const finished = new Promise( r => { done = r } )

    server.bind()
    await new Promise( resolve => server.on( "listening", resolve ) )

    const ourport = server.address().port
    const channel = await prtp.projectrtp.openchannel( { "remote": { "address": "127.0.0.1", "port": ourport, "codec": 0 } }, function( d ) {
      if( "close" === d.action ) done()
    } )

    expect( channel.play( { "files": [
      { "wav": "/tmp/flat.wav", "start": 0, "stop": 60 },
      { "wav": "/tmp/flat2.wav", "start": 0, "stop": 60 },
      { "wav": "/tmp/flat.wav", "start": 100, "stop": 160 },
      { "wav": "/tmp/flat2.wav", "start": 200, "stop": 260 },
      { "wav": "/tmp/flat.wav", "start": 300, "stop": 360 },
      { "wav": "/tmp/flat2.wav", "start": 400, "stop": 460 },
      { "wav": "/tmp/flat.wav", "start": 500, "stop": 560 },
      { "wav": "/tmp/flat2.wav", "start": 600, "stop": 660 },
      { "wav": "/tmp/flat.wav", "start": 700, "stop": 760 },
      { "wav": "/tmp/flat3.wav", "start": 0, "stop": 60 },
    ] } ) ).to.be.true

    /* ~30 packets total (10 files × ~3 packets each) + transitions */
    await new Promise( r => setTimeout( r, 2000 ) )

    channel.close()
    server.close()

    await finished

    /* should have received data without crashing */
    expect( receviedpkcount ).to.be.above( 20 )
  } )

  it( "close channel while file is playing stresses destructor aio cleanup", async function() {

    /*
    Start playback then immediately close the channel. The soundfilereader
    destructor must cancel and reap all in-flight aio operations without
    crashing. Run this multiple times to catch intermittent races.
    */

    this.timeout( 5000 )
    this.slow( 3000 )

    for( let attempt = 0; attempt < 10; attempt++ ) {
      let done
      const finished = new Promise( r => { done = r } )

      const channel = await prtp.projectrtp.openchannel( { "remote": { "address": "127.0.0.1", "port": 20000, "codec": 0 } }, function( d ) {
        if( "close" === d.action ) done()
      } )

      channel.play( { "loop": true, "files": [ { "wav": "/tmp/flat.wav" } ] } )

      /* close after a random short delay (0-50ms) to hit different aio states */
      await new Promise( r => setTimeout( r, Math.floor( Math.random() * 50 ) ) )
      channel.close()

      await finished
    }
  } )

  it( "looping soup of header-only wavs ends and the channel still closes (RTP-42)", async function() {

    /*
    babble-rtp plays a wav with a header and no samples when it cannot fetch
    a prompt. Looping a soup of them used to spin the player inside one tick
    for ever: the channel sent nothing and acted on no command, close
    included. The play must end as completed, and close must still work.
    */

    this.timeout( 4000 )
    this.slow( 1000 )

    const emptywav = "/tmp/rtp42empty.wav"
    await fs.promises.writeFile( emptywav, createwavheader( 0 ) )

    /**
     * @param { Promise< string > } p
     * @returns { Promise< string > }
     */
    const within1s = ( p ) => Promise.race( [ p, new Promise( r => setTimeout( () => r( "timed out" ), 1000 ) ) ] )

    let playended, closed
    const playend = new Promise( r => playended = r )
    const close = new Promise( r => closed = r )

    const channel = await prtp.projectrtp.openchannel( { "remote": { "address": "127.0.0.1", "port": 20000, "codec": 0 } }, function( d ) {
      if( "play" === d.action && "end" === d.event ) playended( d.reason )
      if( "close" === d.action ) closed( "closed" )
    } )

    try {
      expect( channel.play( { "loop": true, "files": [
        { "wav": emptywav }, { "wav": emptywav }, { "wav": emptywav }, { "wav": emptywav }
      ] } ) ).to.be.true

      expect( await within1s( playend ) ).to.equal( "completed" )
      channel.close()
      expect( await within1s( close ) ).to.equal( "closed" )
    } finally {
      /* A spinning player stops only when its file goes, so free the
         channel here whatever happened, or every later test fails too. */
      await fs.promises.unlink( emptywav )
      channel.close()
      await close
    }
  } )

  after( async () => {
    await fs.promises.unlink( "/tmp/flat.wav" )
    await fs.promises.unlink( "/tmp/flat2.wav" )
    await fs.promises.unlink( "/tmp/flat3.wav" )
    await fs.promises.unlink( "/tmp/440sine.wav" )

    await fs.promises.unlink( "/tmp/uksounds.wav" )
  } )
} )
